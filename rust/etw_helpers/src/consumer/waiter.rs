//! The event consumers: the ETW thread and the waiter synchronize through Win32 SRW locks and
//! condition variables, with an `Option<Waker>` for async consumers (with the `futures` feature).
//!
//! Without the `futures` feature, only `core`, `alloc` and Win32 APIs are used here (no `std`),
//! with a view to supporting `no_std` environments that have `alloc`.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
#[cfg(feature = "futures")]
use core::future::Future;
#[cfg(feature = "futures")]
use core::pin::Pin;
#[cfg(feature = "futures")]
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use windows_sys::Win32::System::Diagnostics::Etw::EVENT_RECORD;

use crate::consumer::event_record::{EventRecord, EventRecordOwned};
#[cfg(feature = "futures")]
use crate::consumer::event_waiter::IntoEventStream;
use crate::consumer::event_waiter::sealed::{Connect, Next, SealedToken, Wait};
#[cfg(feature = "futures")]
use crate::consumer::event_waiter::sealed::{NextAsync, WaitAsync};
use crate::consumer::event_waiter::{
    EventOrTimeout, OwnedIter, WithTimeout, call_or_cancel, untimed_event,
};
use crate::consumer::lock::{Guard, Lock};
use crate::consumer::processtrace::*;
use crate::error::*;

trait WaitState {
    fn mark_finished(&mut self);
    #[cfg(feature = "futures")]
    fn waker_mut(&mut self) -> &mut Option<Waker>;
}

fn finish_and_wake<S: WaitState>(shared: &Lock<S>) {
    let mut state = shared.lock();
    state.mark_finished();
    #[cfg(feature = "futures")]
    let waker = state.waker_mut().take();
    state.unlock_and_notify_all();
    #[cfg(feature = "futures")]
    if let Some(waker) = waker {
        let _ = wake_waker(waker);
    }
}

#[cfg(feature = "futures")]
fn register_waker(slot: &mut Option<Waker>, cx: &Context<'_>) -> Option<Waker> {
    match slot {
        Some(w) if w.will_wake(cx.waker()) => None,
        slot => slot.replace(cx.waker().clone()),
    }
}

// A panicking `Waker` (or a panic payload whose `Drop` panics) must not unwind across ETW's
// `extern "system"` callback (which aborts the process) or skip waiting for a lent event to be
// released. Returns `true` if `wake()` panicked.
#[cfg(feature = "futures")]
fn wake_waker(waker: Waker) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || waker.wake())) {
        Ok(()) => false,
        Err(payload) => {
            if let Err(double_panic) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload)))
            {
                core::mem::forget(double_panic);
            }
            true
        }
    }
}

#[cfg(feature = "futures")]
struct ClearWaker<'a, S: WaitState> {
    shared: &'a Lock<S>,
    registered: bool,
}

#[cfg(feature = "futures")]
impl<S: WaitState> Drop for ClearWaker<'_, S> {
    fn drop(&mut self) {
        if self.registered {
            let waker = self.shared.lock().waker_mut().take();
            drop(waker);
        }
    }
}

// Shared async receive loop for both lent and owned consumers: spins briefly before suspending,
// registers the task waker under the lock (cleared on drop/timeout by `ClearWaker`), and arms a
// `futures_timer::Delay` lazily only if `try_take` is pending.
#[cfg(feature = "futures")]
async fn receive_async_with<S: WaitState, T>(
    shared: &Lock<S>,
    timeout: Option<Duration>,
    mut try_take: impl FnMut(&mut Guard<'_, S>) -> Option<Received<T>>,
) -> Received<T> {
    if let Some(received) = crate::consumer::lock::spin(|| try_take(&mut shared.lock())) {
        return received;
    }

    let mut delay: Option<futures_timer::Delay> = None;
    let mut waker_guard = ClearWaker {
        shared,
        registered: false,
    };

    core::future::poll_fn(|cx| {
        let stale_waker = {
            let mut state = shared.lock();
            if let Some(received) = try_take(&mut state) {
                let stale = state.waker_mut().take();
                waker_guard.registered = false;
                drop(state);
                drop(stale);
                return Poll::Ready(received);
            }
            let replaced = register_waker(state.waker_mut(), cx);
            waker_guard.registered = true;
            replaced
        };
        drop(stale_waker);

        if let Some(timeout) = timeout {
            if let Some(delay) = &mut delay {
                if Pin::new(delay).poll(cx).is_ready() {
                    return Poll::Ready(Received::Timeout);
                }
            } else if timeout.is_zero() {
                return Poll::Ready(Received::Timeout);
            } else if std::time::Instant::now().checked_add(timeout).is_some() {
                let d = delay.insert(futures_timer::Delay::new(timeout));
                if Pin::new(d).poll(cx).is_ready() {
                    return Poll::Ready(Received::Timeout);
                }
            }
        }

        Poll::Pending
    })
    .await
}

#[cfg(feature = "futures")]
struct EventPtr(*const EVENT_RECORD);

// SAFETY: only dereferenced by the waiter while the ETW callback owning the record is blocked.
#[cfg(feature = "futures")]
unsafe impl Send for EventPtr {}

enum Slot {
    Empty,
    // The ETW callback has published this event and is blocked until it is released.
    Ready(*const EVENT_RECORD),
    // The event has been handed to the waiter; the ETW callback is still blocked.
    Lent,
    // The waiter is done with the event; the ETW callback returns this result.
    Released(windows_sys::core::HRESULT),
}

struct LentState {
    slot: Slot,
    #[cfg(feature = "futures")]
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    // The trace was cancelled (by `EventTrace::stop()`, a timeout closure returning `false` or
    // panicking, or the waiter being dropped); callbacks stop delivering events immediately.
    cancelled: bool,
}

// SAFETY: the event pointer in `Slot` is only dereferenced by the waiter while the ETW
// callback that owns it is blocked.
unsafe impl Send for LentState {}

impl WaitState for LentState {
    fn mark_finished(&mut self) {
        self.finished = true;
    }

    #[cfg(feature = "futures")]
    fn waker_mut(&mut self) -> &mut Option<Waker> {
        &mut self.waker
    }
}

// Processor of an `EtwEventWaiterBorrowed`: lends each event and blocks until it is released.
struct LentProcessor {
    shared: Arc<Lock<LentState>>,
}

impl EventProcessor for LentProcessor {
    fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error> {
        let mut state = self.shared.lock();
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }
        state.slot = Slot::Ready(core::ptr::from_ref(evt));
        #[cfg(feature = "futures")]
        let waker = state.waker.take();
        #[cfg(feature = "futures")]
        if let Some(waker) = waker {
            state.unlock_and_notify_one();
            let wake_panicked = wake_waker(waker);
            state = self.shared.lock();
            // If waking failed and nobody took the event while the lock was released, reclaim the
            // slot and cancel rather than blocking indefinitely with a dead task. If the waiter
            // already transitioned the slot to `Lent`, fall through to `wait_while` so the pointer
            // stays valid until released.
            if wake_panicked && matches!(state.slot, Slot::Ready(_)) {
                state.slot = Slot::Empty;
                return Err(E_CANCELLED.into_error());
            }
        } else {
            state.notify_one();
        }
        #[cfg(not(feature = "futures"))]
        state.notify_one();

        // `evt` is only valid until this callback returns, so wait for the waiter to release it.
        state.wait_while(None, |s| {
            matches!(s.slot, Slot::Ready(_) | Slot::Lent) && !s.cancelled
        });
        match core::mem::replace(&mut state.slot, Slot::Empty) {
            Slot::Released(hr) if hr == S_OK => Ok(()),
            Slot::Released(hr) => Err(hr.into_error()),
            // Cancelled or waiter dropped without releasing the event.
            _ => Err(E_CANCELLED.into_error()),
        }
    }
}

impl Drop for LentProcessor {
    fn drop(&mut self) {
        finish_and_wake(&self.shared);
    }
}

enum Received<T> {
    Event(T),
    Finished,
    Timeout,
}

/// Receives ETW events from a trace, lending each one straight from the ETW buffer, with no
/// copies. ETW waits until you move on to the next event. Create one with
/// [`EtwEventWaiter::new_borrowed_events`], and start the trace with
/// [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session).
///
/// Prefer [`EtwEventWaiter`] unless you need one of these:
///
/// - The original `EVENT_RECORD`, for APIs such as `TdhGetEventInformation`: only borrowed events
///   return it from [`EventRecord::as_raw`].
/// - Less memory: no events are queued, which matters if they're large and handled slowly.
/// - Speed with large events (tens of kilobytes). For smaller ones, handing each event over between
///   threads costs more than copying it.
///
/// ```no_run
/// use etw_helpers::consumer::prelude::*;
/// use etw_helpers::consumer::EtwEventWaiter;
///
/// let mut waiter = EventConsumer::from_file("sample.etl", EtwEventWaiter::new_borrowed_events())?;
/// while let Some(evt) = waiter.next() {
///     println!("event {}", evt.get_event_header().EventDescriptor.Id);
/// }
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// Implements [`EventIterator`](crate::consumer::EventIterator) and
/// [`EventWaiter`](crate::consumer::EventWaiter), and with the `futures` feature also
/// [`EventIteratorAsync`](crate::consumer::EventIteratorAsync) and
/// [`EventWaiterAsync`](crate::consumer::EventWaiterAsync).
///
/// Events borrow the waiter mutably, and the ETW callback thread stays blocked until that borrow
/// ends. Holding an event across the next call to `next()` is a compile error:
///
/// ```compile_fail
/// # use etw_helpers::consumer::{EtwEventWaiterBorrowed, EventIterator};
/// # fn f(waiter: &mut EtwEventWaiterBorrowed) {
/// let first = waiter.next();
/// let second = waiter.next(); // error[E0499]: cannot borrow `*waiter` as mutable more than once
/// drop(first);
/// # }
/// ```
pub struct EtwEventWaiterBorrowed {
    shared: Arc<Lock<LentState>>,
    // True while a lent event returned by `next()` / `next_async()` has not yet been released;
    // lets `wait()` / `wait_async()` skip locking when nothing is lent.
    lent: bool,
    // Until the trace starts.
    processor: Option<LentProcessor>,
}

impl EtwEventWaiterBorrowed {
    // See `EtwEventWaiter::new_borrowed_events`.
    pub(crate) fn new() -> Self {
        let shared = Arc::new(Lock::new(LentState {
            slot: Slot::Empty,
            #[cfg(feature = "futures")]
            waker: None,
            finished: false,
            cancelled: false,
        }));
        EtwEventWaiterBorrowed {
            shared: shared.clone(),
            lent: false,
            processor: Some(LentProcessor { shared }),
        }
    }

    // Releases any previously lent event and waits for the next one under a single initial lock
    // acquisition, until ProcessTrace has completed or `timeout` elapses. Once cancelled, rejects
    // any event still in the slot and waits for ProcessTrace to finish.
    fn receive(&mut self, timeout: Option<Duration>) -> Received<*const EVENT_RECORD> {
        let mut state = self.shared.lock();
        release_lent(&mut self.lent, &mut state);
        loop {
            state.wait_while(timeout, |s| {
                !matches!(s.slot, Slot::Ready(_)) && !s.finished
            });
            match state.slot {
                Slot::Ready(_) if state.cancelled => {
                    state.slot = Slot::Released(E_CANCELLED);
                    state.notify_one();
                }
                Slot::Ready(evt) => {
                    state.slot = Slot::Lent;
                    return Received::Event(evt);
                }
                _ if state.finished => return Received::Finished,
                _ => return Received::Timeout,
            }
        }
    }

    // Async version of `receive`, which also releases any previously lent event under its first lock
    // acquisition. Dropping the future before it completes is cancel-safe: the
    // slot only transitions to `Lent` on the poll that returns `Ready(Event(_))`.
    #[cfg(feature = "futures")]
    async fn receive_async(&mut self, timeout: Option<Duration>) -> Received<EventPtr> {
        let lent = &mut self.lent;
        receive_async_with(&self.shared, timeout, |state| {
            release_lent(lent, state);
            match state.slot {
                Slot::Ready(_) if state.cancelled => {
                    state.slot = Slot::Released(E_CANCELLED);
                    state.notify_one();
                    None
                }
                Slot::Ready(evt) => {
                    state.slot = Slot::Lent;
                    Some(Received::Event(EventPtr(evt)))
                }
                _ if state.finished => Some(Received::Finished),
                _ => None,
            }
        })
        .await
    }

    // SAFETY: `Received::Event(evt)` must have transitioned `slot` to `Slot::Lent` with `evt`
    // pointing to the blocked ETW callback's `EVENT_RECORD`.
    unsafe fn finish_next(
        &mut self,
        received: Received<*const EVENT_RECORD>,
    ) -> Option<EventOrTimeout<'_>> {
        match received {
            Received::Event(evt) => {
                self.lent = true;
                Some(EventOrTimeout::Event(unsafe {
                    EventRecord::from_ref(&*evt)
                }))
            }
            Received::Timeout => Some(EventOrTimeout::Timeout),
            Received::Finished => None,
        }
    }

    // SAFETY: `Received::Event(evt)` must have transitioned `slot` to `Slot::Lent` with `evt`
    // pointing to the blocked ETW callback's `EVENT_RECORD`.
    unsafe fn finish_wait<F>(
        &mut self,
        received: Received<*const EVENT_RECORD>,
        f: F,
    ) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let evt = match received {
            Received::Event(evt) => evt,
            Received::Timeout => {
                call_or_cancel(self, f, EventOrTimeout::Timeout, Self::cancel);
                return Ok(());
            }
            Received::Finished => return Err(E_TRACE_FINISHED.into_error()),
        };

        // Created before `f` runs so the callback is released even if `f` panics.
        let mut reply = Reply {
            shared: &self.shared,
            hr: E_CANCELLED,
        };

        // SAFETY: the ETW callback that owns this event is blocked until `reply` is dropped,
        // which can only happen after `f` has returned (or unwound).
        if f(EventOrTimeout::Event(unsafe {
            EventRecord::from_ref(&*evt)
        })) {
            reply.hr = S_OK;
        }

        Ok(())
    }

    fn cancel(&mut self) {
        self.lent = false;
        let mut state = self.shared.lock();
        state.cancelled = true;
        if matches!(state.slot, Slot::Ready(_) | Slot::Lent) {
            state.slot = Slot::Released(E_CANCELLED);
        }
        #[cfg(feature = "futures")]
        let stale_waker = state.waker.take();
        state.unlock_and_notify_all();
        #[cfg(feature = "futures")]
        drop(stale_waker);
    }
}

impl Drop for EtwEventWaiterBorrowed {
    fn drop(&mut self) {
        // Releases a callback blocked on a lent event, which then stops the trace.
        self.cancel();
    }
}

impl Connect for EtwEventWaiterBorrowed {
    fn take_processor(&mut self, _: SealedToken) -> impl EventProcessor + 'static + use<> {
        self.processor
            .take()
            .expect("the trace was already started")
    }

    fn cancel(&mut self, _: SealedToken) {
        EtwEventWaiterBorrowed::cancel(self);
    }
}

impl Next for EtwEventWaiterBorrowed {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterBorrowed")
    )]
    fn next_timeout(&mut self, timeout: Option<Duration>) -> Option<EventOrTimeout<'_>> {
        // Requiring `&mut self` guarantees any previously returned event is no longer referenced;
        // `receive` releases it under the same initial lock acquisition.
        let received = self.receive(timeout);
        // SAFETY: `receive` transitions `slot` to `Lent` before returning `Received::Event`.
        unsafe { self.finish_next(received) }
    }
}

#[cfg(feature = "futures")]
impl NextAsync for EtwEventWaiterBorrowed {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterBorrowed", future = true)
    )]
    async fn next_timeout_async(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<EventOrTimeout<'_>> {
        // Requiring `&mut self` guarantees any previously returned event is no longer referenced;
        // `receive_async` releases it.
        let received = match self.receive_async(timeout).await {
            Received::Event(evt) => Received::Event(evt.0),
            Received::Timeout => Received::Timeout,
            Received::Finished => Received::Finished,
        };
        // SAFETY: `receive_async` transitions `slot` to `Lent` before returning `Received::Event`.
        unsafe { self.finish_next(received) }
    }
}

impl Wait for EtwEventWaiterBorrowed {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterBorrowed")
    )]
    fn wait<F>(&mut self, timeout: Option<Duration>, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let received = self.receive(timeout);
        // SAFETY: `receive` transitions `slot` to `Lent` before returning `Received::Event`.
        unsafe { self.finish_wait(received, f) }
    }
}

#[cfg(feature = "futures")]
impl WaitAsync for EtwEventWaiterBorrowed {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterBorrowed", future = true)
    )]
    async fn wait_async<F>(&mut self, timeout: Option<Duration>, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let received = match self.receive_async(timeout).await {
            Received::Event(evt) => Received::Event(evt.0),
            Received::Timeout => Received::Timeout,
            Received::Finished => Received::Finished,
        };
        // SAFETY: `receive_async` transitions `slot` to `Lent` before returning `Received::Event`.
        unsafe { self.finish_wait(received, f) }
    }
}

// Lets the ETW callback return from the event last returned by `next()` / `next_async()`, if any.
fn release_lent(lent: &mut bool, state: &mut Guard<'_, LentState>) {
    if core::mem::take(lent) && matches!(state.slot, Slot::Lent) {
        state.slot = Slot::Released(S_OK);
        state.notify_one();
    }
}

// Releases the lent event when dropped, so the ETW callback is released even if the event
// handler panics (with `E_CANCELLED`, which stops the trace).
struct Reply<'a> {
    shared: &'a Lock<LentState>,
    hr: windows_sys::core::HRESULT,
}

impl Drop for Reply<'_> {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.slot = Slot::Released(self.hr);
        state.unlock_and_notify_one();
    }
}

struct OwnedState {
    queue: VecDeque<EventRecordOwned>,
    capacity: usize,
    #[cfg(feature = "futures")]
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    // The trace was cancelled (or the waiter dropped); the callback stops queueing events.
    cancelled: bool,
}

impl OwnedState {
    // Moves every queued event into `batch`, which must be empty, and returns the first. Swapping
    // the two reuses their allocations.
    fn take_batch(&mut self, batch: &mut VecDeque<EventRecordOwned>) -> Option<EventRecordOwned> {
        debug_assert!(batch.is_empty());
        core::mem::swap(&mut self.queue, batch);
        batch.pop_front()
    }
}

impl WaitState for OwnedState {
    fn mark_finished(&mut self) {
        self.finished = true;
    }

    #[cfg(feature = "futures")]
    fn waker_mut(&mut self) -> &mut Option<Waker> {
        &mut self.waker
    }
}

// Processor of an `EtwEventWaiter`: copies each event into a bounded queue.
struct OwnedProcessor {
    shared: Arc<Lock<OwnedState>>,
}

impl EventProcessor for OwnedProcessor {
    fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error> {
        // SAFETY: `OwnedProcessor` is only reachable via `EventConsumer::from_*` (sealed), so
        // ETW guarantees `evt` and its referenced buffers are valid for this callback.
        let evt = unsafe { EventRecordOwned::from_raw(evt) };

        let mut state = self.shared.lock();
        // Blocks while the queue is full.
        state.wait_while(None, |s| s.queue.len() >= s.capacity.max(1) && !s.cancelled);
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }
        state.queue.push_back(evt);
        let capacity = state.capacity;
        #[cfg(feature = "futures")]
        let waker = state.waker.take();
        if capacity != 0 {
            state.unlock_and_notify_one();
            #[cfg(feature = "futures")]
            if let Some(waker) = waker {
                let _ = wake_waker(waker);
            }
            return Ok(());
        }

        // No buffering: hand the event over directly, without waiting for it to be handled.
        #[cfg(feature = "futures")]
        if let Some(waker) = waker {
            state.unlock_and_notify_one();
            let _ = wake_waker(waker);
            state = self.shared.lock();
        } else {
            state.notify_one();
        }
        #[cfg(not(feature = "futures"))]
        state.notify_one();

        state.wait_while(None, |s| !s.queue.is_empty() && !s.cancelled);
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }

        Ok(())
    }
}

impl Drop for OwnedProcessor {
    fn drop(&mut self) {
        finish_and_wake(&self.shared);
    }
}

/// Receives copies of ETW events from a trace. The ETW callback copies each event into a queue,
/// so ProcessTrace only waits while the queue is full. Start the trace with
/// [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session).
///
/// ```no_run
/// use etw_helpers::consumer::prelude::*;
/// use etw_helpers::consumer::EtwEventWaiter;
///
/// let mut waiter = EventConsumer::from_file("sample.etl", EtwEventWaiter::new(1024))?;
/// while let Some(evt) = waiter.next() {
///     println!("event {}", evt.get_event_header().EventDescriptor.Id);
/// }
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// To borrow events from the ETW buffer instead of copying them, opt in with
/// [`new_borrowed_events`](Self::new_borrowed_events).
///
/// Events are always owned (`evt.is_owned()`). Events queued before ProcessTrace completes are
/// still returned afterwards. Returning `false` from a `wait_for_single_event*` closure (or panicking
/// in it) stops the trace and discards any events still queued. Iterating the waiter by value
/// ([`IntoIterator`]) yields its events as an ordinary [`Iterator`]; with the `futures` feature,
/// [`IntoEventStream`](crate::consumer::IntoEventStream) yields them as a `futures_core::Stream`.
pub struct EtwEventWaiter {
    shared: Arc<Lock<OwnedState>>,
    // Events already taken from the queue, to return before taking any more. Taking the whole queue
    // at once saves locking, and waking a callback blocked on a full queue, for every event.
    batch: VecDeque<EventRecordOwned>,
    // Until the trace starts.
    processor: Option<OwnedProcessor>,
}

impl EtwEventWaiter {
    /// Creates a waiter that queues copies of up to `event_buffer_count` events. The waiter takes
    /// all the queued events at once, so up to `event_buffer_count` more can be queued while it
    /// returns those. With 0, each event is handed over directly, but the ETW callback still doesn't
    /// wait for it to be handled.
    pub fn new(event_buffer_count: usize) -> Self {
        let shared = Arc::new(Lock::new(OwnedState {
            queue: VecDeque::with_capacity(event_buffer_count.max(1)),
            capacity: event_buffer_count,
            #[cfg(feature = "futures")]
            waker: None,
            finished: false,
            cancelled: false,
        }));
        EtwEventWaiter {
            shared: shared.clone(),
            batch: VecDeque::with_capacity(event_buffer_count.max(1)),
            processor: Some(OwnedProcessor { shared }),
        }
    }

    /// Like [`new`](Self::new), but the waiter gives up waiting for an event after `timeout`,
    /// returning [`EventOrTimeout::Timeout`].
    pub fn new_with_timeout(event_buffer_count: usize, timeout: Duration) -> WithTimeout<Self> {
        WithTimeout::new(Self::new(event_buffer_count), timeout)
    }

    /// Creates a waiter that lends each event straight from the ETW buffer instead of copying it,
    /// blocking ETW until you move on to the next event. See [`EtwEventWaiterBorrowed`] for when
    /// that's worthwhile.
    pub fn new_borrowed_events() -> EtwEventWaiterBorrowed {
        EtwEventWaiterBorrowed::new()
    }

    /// Like [`new_borrowed_events`](Self::new_borrowed_events), but the waiter gives up waiting for
    /// an event after `timeout`, returning [`EventOrTimeout::Timeout`].
    pub fn new_borrowed_events_with_timeout(
        timeout: Duration,
    ) -> WithTimeout<EtwEventWaiterBorrowed> {
        WithTimeout::new(Self::new_borrowed_events(), timeout)
    }

    // Waits for the next queued event, until ProcessTrace has completed or `timeout` elapses.
    fn receive(&mut self, timeout: Option<Duration>) -> Received<EventRecordOwned> {
        if let Some(evt) = self.batch.pop_front() {
            return Received::Event(evt);
        }
        let mut state = self.shared.lock();
        state.wait_while(timeout, |s| s.queue.is_empty() && !s.finished);
        // Events queued before ProcessTrace completed are still delivered, unless cancelled.
        if let Some(evt) = state.take_batch(&mut self.batch) {
            state.unlock_and_notify_one(); // There is room in the queue again
            return Received::Event(evt);
        }
        if state.finished {
            Received::Finished
        } else {
            Received::Timeout
        }
    }

    #[cfg(feature = "futures")]
    async fn receive_async(&mut self, timeout: Option<Duration>) -> Received<EventRecordOwned> {
        if let Some(evt) = self.batch.pop_front() {
            return Received::Event(evt);
        }
        let batch = &mut self.batch;
        receive_async_with(&self.shared, timeout, |state| {
            if let Some(evt) = state.take_batch(batch) {
                state.notify_one();
                Some(Received::Event(evt))
            } else if state.finished {
                Some(Received::Finished)
            } else {
                None
            }
        })
        .await
    }

    fn next_owned(&mut self, timeout: Option<Duration>) -> Option<EventOrTimeout<'static>> {
        match self.receive(timeout) {
            Received::Event(evt) => Some(EventOrTimeout::Event(EventRecord::from_owned(evt))),
            Received::Timeout => Some(EventOrTimeout::Timeout),
            Received::Finished => None,
        }
    }

    #[cfg(feature = "futures")]
    async fn next_owned_async(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<EventOrTimeout<'static>> {
        match self.receive_async(timeout).await {
            Received::Event(evt) => Some(EventOrTimeout::Event(EventRecord::from_owned(evt))),
            Received::Timeout => Some(EventOrTimeout::Timeout),
            Received::Finished => None,
        }
    }

    #[cfg(feature = "futures")]
    fn poll_next_owned(&mut self, cx: &mut Context<'_>) -> Poll<Option<EventRecord<'static>>> {
        if let Some(evt) = self.batch.pop_front() {
            return Poll::Ready(Some(EventRecord::from_owned(evt)));
        }
        let mut state = self.shared.lock();
        if let Some(evt) = state.take_batch(&mut self.batch) {
            let stale_waker = state.waker.take();
            state.unlock_and_notify_one();
            drop(stale_waker);
            return Poll::Ready(Some(EventRecord::from_owned(evt)));
        }
        if state.finished {
            let stale_waker = state.waker.take();
            drop(state);
            drop(stale_waker);
            return Poll::Ready(None);
        }
        let stale_waker = register_waker(&mut state.waker, cx);
        drop(state);
        drop(stale_waker);
        Poll::Pending
    }

    #[cfg(feature = "futures")]
    fn clear_waker(&self) {
        let waker = self.shared.lock().waker.take();
        drop(waker);
    }

    // Stops queueing events, which fails the callback's pending or next event and so stops the
    // trace. Events still queued are discarded.
    fn cancel(&mut self) {
        self.batch.clear();
        let mut state = self.shared.lock();
        state.cancelled = true;
        state.queue.clear();
        #[cfg(feature = "futures")]
        let stale_waker = state.waker.take();
        state.unlock_and_notify_all();
        #[cfg(feature = "futures")]
        drop(stale_waker);
    }

    // Used by `EventTrace::stop()` on log files: cancels if ProcessTrace is still running, but is
    // a no-op (preserving unread queued events) once ProcessTrace has already completed.
    fn stop_if_running(&mut self) {
        let mut state = self.shared.lock();
        if state.finished {
            return;
        }
        state.cancelled = true;
        state.queue.clear();
        #[cfg(feature = "futures")]
        let stale_waker = state.waker.take();
        state.unlock_and_notify_all();
        self.batch.clear();
        #[cfg(feature = "futures")]
        drop(stale_waker);
    }
}

impl Drop for EtwEventWaiter {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Connect for EtwEventWaiter {
    fn take_processor(&mut self, _: SealedToken) -> impl EventProcessor + 'static + use<> {
        self.processor
            .take()
            .expect("the trace was already started")
    }

    fn cancel(&mut self, _: SealedToken) {
        self.stop_if_running();
    }
}

impl Next for EtwEventWaiter {
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EtwEventWaiter"))]
    fn next_timeout(&mut self, timeout: Option<Duration>) -> Option<EventOrTimeout<'_>> {
        self.next_owned(timeout)
    }
}

#[cfg(feature = "futures")]
impl NextAsync for EtwEventWaiter {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiter", future = true)
    )]
    async fn next_timeout_async(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<EventOrTimeout<'_>> {
        self.next_owned_async(timeout).await
    }
}

impl Wait for EtwEventWaiter {
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EtwEventWaiter"))]
    fn wait<F>(&mut self, timeout: Option<Duration>, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let Some(evt) = self.next_owned(timeout) else {
            return Err(E_TRACE_FINISHED.into_error());
        };

        call_or_cancel(self, f, evt, Self::cancel);

        Ok(())
    }
}

#[cfg(feature = "futures")]
impl WaitAsync for EtwEventWaiter {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiter", future = true)
    )]
    async fn wait_async<F>(&mut self, timeout: Option<Duration>, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let Some(evt) = self.next_owned_async(timeout).await else {
            return Err(E_TRACE_FINISHED.into_error());
        };

        call_or_cancel(self, f, evt, Self::cancel);

        Ok(())
    }
}

impl IntoIterator for EtwEventWaiter {
    type Item = EventRecord<'static>;
    type IntoIter = OwnedIter<Self>;

    fn into_iter(self) -> OwnedIter<Self> {
        OwnedIter(self)
    }
}

impl Iterator for OwnedIter<EtwEventWaiter> {
    type Item = EventRecord<'static>;

    fn next(&mut self) -> Option<EventRecord<'static>> {
        self.0.next_owned(None).map(untimed_event)
    }
}

impl IntoIterator for WithTimeout<EtwEventWaiter> {
    type Item = EventOrTimeout<'static>;
    type IntoIter = OwnedIter<Self>;

    fn into_iter(self) -> OwnedIter<Self> {
        OwnedIter(self)
    }
}

impl Iterator for OwnedIter<WithTimeout<EtwEventWaiter>> {
    type Item = EventOrTimeout<'static>;

    fn next(&mut self) -> Option<EventOrTimeout<'static>> {
        self.0.consumer.next_owned(Some(self.0.timeout))
    }
}

#[cfg(feature = "futures")]
/// A [`Stream`](futures_core::Stream) over the events of an [`EtwEventWaiter`], returned by its
/// [`into_stream`](IntoEventStream::into_stream).
pub struct OwnedStream(EtwEventWaiter);

#[cfg(feature = "futures")]
impl futures_core::Stream for OwnedStream {
    type Item = EventRecord<'static>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_next_owned(cx)
    }
}

#[cfg(feature = "futures")]
impl IntoEventStream for EtwEventWaiter {
    type Item = EventRecord<'static>;
    type Stream = OwnedStream;

    fn into_stream(self) -> OwnedStream {
        OwnedStream(self)
    }
}

#[cfg(feature = "futures")]
/// A [`Stream`](futures_core::Stream) over the events of an [`EtwEventWaiter`] created with a timeout,
/// returned by its [`into_stream`](IntoEventStream::into_stream).
pub struct TimedOwnedStream {
    consumer: EtwEventWaiter,
    timeout: Duration,
    // When the current wait times out; `None` between waits.
    deadline: Option<std::time::Instant>,
    // Creating, resetting or dropping a `Delay` wakes futures-timer's helper thread, so this is left
    // running when an event arrives and only reset once it fires. It never fires after `deadline`,
    // since every wait has the same timeout.
    delay: Option<futures_timer::Delay>,
}

#[cfg(feature = "futures")]
impl TimedOwnedStream {
    fn poll_timeout(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if self.timeout.is_zero() {
            return Poll::Ready(());
        }
        let mut now = std::time::Instant::now();
        let deadline = match self.deadline {
            Some(deadline) => deadline,
            None => {
                // A timeout too large to represent never expires.
                let Some(deadline) = now.checked_add(self.timeout) else {
                    return Poll::Pending;
                };
                *self.deadline.insert(deadline)
            }
        };
        while now < deadline {
            let delay = self
                .delay
                .get_or_insert_with(|| futures_timer::Delay::new(deadline - now));
            if Pin::new(&mut *delay).poll(cx).is_pending() {
                return Poll::Pending;
            }
            // It may have been set for an earlier wait.
            now = std::time::Instant::now();
            if now < deadline {
                delay.reset(deadline - now);
            }
        }
        Poll::Ready(())
    }
}

#[cfg(feature = "futures")]
impl futures_core::Stream for TimedOwnedStream {
    type Item = EventOrTimeout<'static>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let item = match this.consumer.poll_next_owned(cx) {
            Poll::Ready(Some(evt)) => Some(EventOrTimeout::Event(evt)),
            Poll::Ready(None) => {
                this.delay = None;
                None
            }
            Poll::Pending => {
                if this.poll_timeout(cx).is_pending() {
                    return Poll::Pending;
                }
                this.consumer.clear_waker();
                Some(EventOrTimeout::Timeout)
            }
        };
        this.deadline = None;
        Poll::Ready(item)
    }
}

#[cfg(feature = "futures")]
impl IntoEventStream for WithTimeout<EtwEventWaiter> {
    type Item = EventOrTimeout<'static>;
    type Stream = TimedOwnedStream;

    fn into_stream(self) -> TimedOwnedStream {
        TimedOwnedStream {
            consumer: self.consumer,
            timeout: self.timeout,
            deadline: None,
            delay: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use windows_sys::Win32::System::Diagnostics::Etw::EVENT_RECORD;

    use super::{EtwEventWaiter, Slot};
    use crate::consumer::EventIterator;
    use crate::consumer::event_waiter::sealed::{Connect, SealedToken};
    use crate::consumer::processtrace::EventProcessor;

    // Cancelling a lent waiter while its slot is empty must reject a racing callback immediately
    // rather than letting it publish and block indefinitely.
    #[test]
    fn lent_cancel_before_publish_rejects_callback() {
        let mut lent = EtwEventWaiter::new_borrowed_events();
        let processor = lent.take_processor(SealedToken::new());
        lent.cancel();

        let record = EVENT_RECORD::default();
        let err = processor.on_event_raw(&record).unwrap_err();
        assert_eq!(err.code(), crate::error::E_CANCELLED);
        assert!(matches!(lent.shared.lock().slot, Slot::Empty));
    }

    fn queue_events(processor: &impl EventProcessor, keywords: core::ops::Range<u64>) {
        for keyword in keywords {
            let mut record = EVENT_RECORD::default();
            record.EventHeader.EventDescriptor.Keyword = keyword;
            processor.on_event_raw(&record).unwrap();
        }
    }

    fn drain(waiter: &mut EtwEventWaiter) -> Vec<u64> {
        core::iter::from_fn(|| {
            EventIterator::next(waiter).map(|e| e.get_event_header().EventDescriptor.Keyword)
        })
        .collect()
    }

    // Events the waiter has already taken from the queue come before ones queued since, and are kept
    // or discarded along with them when the trace is stopped after or before completing.
    #[test]
    fn owned_batch_is_ordered_and_follows_stop() {
        for stop_before_complete in [false, true] {
            let mut owned = EtwEventWaiter::new(3);
            let processor = owned.take_processor(SealedToken::new());
            queue_events(&processor, 0..3);
            assert!(EventIterator::next(&mut owned).is_some());
            queue_events(&processor, 3..6);

            if stop_before_complete {
                Connect::cancel(&mut owned, SealedToken::new());
                drop(processor);
                assert!(drain(&mut owned).is_empty());
            } else {
                drop(processor);
                Connect::cancel(&mut owned, SealedToken::new());
                assert_eq!(drain(&mut owned), [1, 2, 3, 4, 5]);
            }
        }
    }

    // The stream's timer keeps running when an event arrives, but must not cut the next wait short.
    #[cfg(feature = "futures")]
    #[test]
    fn timed_owned_stream_restarts_timeout_after_event() {
        use core::pin::pin;
        use core::task::{Context, Waker};
        use core::time::Duration;

        use futures::StreamExt;
        use futures_core::Stream;

        use crate::consumer::{EventOrTimeout, IntoEventStream};

        const TIMEOUT: Duration = Duration::from_millis(200);

        let mut waiter = EtwEventWaiter::new_with_timeout(4, TIMEOUT);
        let processor = waiter.take_processor(SealedToken::new());
        let mut stream = pin!(waiter.into_stream());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(stream.as_mut().poll_next(&mut cx).is_pending());
        std::thread::sleep(TIMEOUT / 2);
        queue_events(&processor, 0..1);

        futures::executor::block_on(async {
            assert!(matches!(
                stream.next().await,
                Some(EventOrTimeout::Event(_))
            ));
            for _ in 0..2 {
                let start = std::time::Instant::now();
                assert!(matches!(stream.next().await, Some(EventOrTimeout::Timeout)));
                assert!(start.elapsed() >= TIMEOUT);
            }
        });
    }

    // A panicking `Waker` (including one whose panic payload panics on `Drop`) must neither unwind
    // out of `on_event_raw` nor leave a dangling pointer in `Slot::Ready`, and dropping a pending
    // future must unregister its `Waker`.
    #[cfg(feature = "futures")]
    #[test]
    fn panicking_and_cancelled_wakers_are_safe() {
        use alloc::sync::Arc;
        use alloc::task::Wake;
        use core::future::Future;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};

        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("payload drop panicked");
            }
        }

        struct PanickingWake;
        impl Wake for PanickingWake {
            fn wake(self: Arc<Self>) {
                std::panic::panic_any(PanicOnDrop);
            }
        }

        // Lent: panicking waker with panicking payload Drop cancels cleanly and clears Slot::Ready.
        let mut lent = EtwEventWaiter::new_borrowed_events();
        let processor = lent.take_processor(SealedToken::new());
        let waker = Waker::from(Arc::new(PanickingWake));
        {
            let mut fut = pin!(lent.receive_async(None));
            let mut cx = Context::from_waker(&waker);
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            let record = EVENT_RECORD::default();
            let err = processor.on_event_raw(&record).unwrap_err();
            assert_eq!(err.code(), crate::error::E_CANCELLED);
        }
        assert!(matches!(lent.shared.lock().slot, Slot::Empty));

        // Lent: dropping a pending future clears the registered waker.
        let mut lent2 = EtwEventWaiter::new_borrowed_events();
        let shared2 = lent2.shared.clone();
        let waker_arc = Arc::new(PanickingWake);
        {
            let waker2 = Waker::from(waker_arc.clone());
            let mut fut = pin!(lent2.receive_async(None));
            let mut cx = Context::from_waker(&waker2);
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            assert!(shared2.lock().waker.is_some());
        }
        assert!(shared2.lock().waker.is_none());
        assert_eq!(Arc::strong_count(&waker_arc), 1);

        // Owned: panicking waker with panicking payload Drop does not unwind out of `on_event_raw`.
        let mut owned = EtwEventWaiter::new(4);
        let owned_proc = owned.take_processor(SealedToken::new());
        let waker3 = Waker::from(Arc::new(PanickingWake));
        {
            let mut fut = pin!(owned.receive_async(None));
            let mut cx = Context::from_waker(&waker3);
            assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
            let record = EVENT_RECORD::default();
            owned_proc.on_event_raw(&record).unwrap();
        }
        assert!(owned.shared.lock().waker.is_none());
    }

    // `TimedOwnedStream::poll_next` must unregister its `Waker` on both zero and nonzero timeouts.
    #[cfg(feature = "futures")]
    #[test]
    fn timed_owned_stream_clears_waker_on_timeout() {
        use alloc::sync::Arc;
        use alloc::task::Wake;
        use core::pin::pin;
        use core::task::{Context, Poll, Waker};
        use core::time::Duration;

        use futures_core::Stream;

        use crate::consumer::{EventOrTimeout, IntoEventStream};

        struct NotifyWake(std::sync::mpsc::SyncSender<()>);
        impl Wake for NotifyWake {
            fn wake(self: Arc<Self>) {
                let _ = self.0.try_send(());
            }
        }

        // Zero timeout: returns Timeout immediately without arming a timer or leaving a waker.
        let waiter = EtwEventWaiter::new_with_timeout(4, Duration::ZERO);
        let shared = waiter.consumer.shared.clone();
        let mut stream = pin!(waiter.into_stream());
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let waker_arc = Arc::new(NotifyWake(tx));
        {
            let waker = Waker::from(waker_arc.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(matches!(
                stream.as_mut().poll_next(&mut cx),
                Poll::Ready(Some(EventOrTimeout::Timeout))
            ));
        }
        assert!(shared.lock().waker.is_none());
        assert_eq!(Arc::strong_count(&waker_arc), 1);

        // Nonzero timeout: registers waker while pending, then clears it upon Timeout.
        let waiter = EtwEventWaiter::new_with_timeout(4, Duration::from_millis(20));
        let shared = waiter.consumer.shared.clone();
        let mut stream = pin!(waiter.into_stream());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let waker_arc = Arc::new(NotifyWake(tx));
        {
            let waker = Waker::from(waker_arc.clone());
            let mut cx = Context::from_waker(&waker);
            assert!(matches!(stream.as_mut().poll_next(&mut cx), Poll::Pending));
            assert!(shared.lock().waker.is_some());
            rx.recv_timeout(Duration::from_secs(5))
                .expect("timer did not wake task");
            assert!(matches!(
                stream.as_mut().poll_next(&mut cx),
                Poll::Ready(Some(EventOrTimeout::Timeout))
            ));
        }
        assert!(shared.lock().waker.is_none());
    }
}
