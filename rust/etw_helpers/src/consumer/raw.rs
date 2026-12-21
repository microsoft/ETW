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
use core::task::Waker;
#[cfg(feature = "futures")]
use core::task::{Context, Poll};
use core::time::Duration;

use windows_sys::Win32::System::Diagnostics::Etw::EVENT_RECORD;

use crate::consumer::event_record::{EventRecord, EventRecordOwned};
use crate::consumer::event_waiter::sealed::{Connect, Next, NextOwned, Wait};
#[cfg(feature = "futures")]
use crate::consumer::event_waiter::sealed::{NextAsync, NextOwnedAsync, PollNextOwned, WaitAsync};
use crate::consumer::event_waiter::{EventOrTimeout, OwnedIter, WithTimeout, call_or_cancel};
use crate::consumer::lock::{Deadline, Lock};
use crate::consumer::processtrace::*;
use crate::error::*;

#[cfg(feature = "futures")]
fn register_waker(slot: &mut Option<Waker>, cx: &Context<'_>) {
    match slot {
        Some(w) if w.will_wake(cx.waker()) => {}
        slot => *slot = Some(cx.waker().clone()),
    }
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
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    waiter_dropped: bool,
}

// SAFETY: the event pointer in `Slot` is only dereferenced by the waiter while the ETW
// callback that owns it is blocked.
unsafe impl Send for LentState {}

// Processor of an `EtwEventWaiter` / `EtwEventAsyncStream`: lends each event and blocks until
// it is released.
struct LentProcessor {
    shared: Arc<Lock<LentState>>,
}

impl EventProcessor for LentProcessor {
    fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error> {
        let mut state = self.shared.lock();
        if state.waiter_dropped {
            return Err(E_CANCELLED.into_error());
        }
        state.slot = Slot::Ready(core::ptr::from_ref(evt));
        self.shared.notify_all();
        if let Some(waker) = state.waker.take() {
            drop(state);
            waker.wake();
            state = self.shared.lock();
        }

        // `evt` is only valid until this callback returns, so wait for the waiter to release it.
        state.wait_while(Deadline::NEVER, |s| {
            matches!(s.slot, Slot::Ready(_) | Slot::Lent) && !s.waiter_dropped
        });
        match core::mem::replace(&mut state.slot, Slot::Empty) {
            Slot::Released(hr) if hr == S_OK => Ok(()),
            Slot::Released(hr) => Err(hr.into_error()),
            // The waiter was dropped without releasing the event.
            _ => Err(E_CANCELLED.into_error()),
        }
    }
}

impl Drop for LentProcessor {
    fn drop(&mut self) {
        let waker = {
            let mut state = self.shared.lock();
            state.finished = true;
            self.shared.notify_all();
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

enum Received<T> {
    Event(T),
    Finished,
    Timeout,
}

/// Receives ETW events from a trace, lending each one straight from the ETW buffer, with no
/// copies. ETW waits until you move on to the next event. Start the trace with
/// [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session).
///
/// ```no_run
/// use etw_helpers::consumer::prelude::*;
/// use etw_helpers::consumer::EtwEventWaiter;
///
/// let mut waiter = EventConsumer::from_file("sample.etl", EtwEventWaiter::new())?;
/// while let Some(evt) = waiter.next() {
///     println!("event {}", evt.get_event_header().EventDescriptor.Id);
/// }
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// Implements [`EventIterator`](crate::consumer::EventIterator) and
/// [`EventWaiter`](crate::consumer::EventWaiter), and with the `futures` feature also
/// [`EventWaiterAsync`](crate::consumer::EventWaiterAsync). For a lending async iterator, use
/// `EtwEventAsyncStream`. To let ProcessTrace run ahead of a slow consumer, use
/// [`new_owned_events`](Self::new_owned_events).
///
/// Events borrow the waiter mutably, and the ETW callback thread stays blocked until that borrow
/// ends. Holding an event across the next call to `next()` is a compile error:
///
/// ```compile_fail
/// # use etw_helpers::consumer::{EtwEventWaiter, EventIterator};
/// # fn f(waiter: &mut EtwEventWaiter) {
/// let first = waiter.next();
/// let second = waiter.next(); // error[E0499]: cannot borrow `*waiter` as mutable more than once
/// drop(first);
/// # }
/// ```
pub struct EtwEventWaiter {
    shared: Arc<Lock<LentState>>,
    // Set once a closure returns `false` (or panics) on a timeout; any later event is rejected.
    cancelled: bool,
    // Until the trace starts.
    processor: Option<LentProcessor>,
}

impl Default for EtwEventWaiter {
    fn default() -> Self {
        let shared = Arc::new(Lock::new(LentState {
            slot: Slot::Empty,
            waker: None,
            finished: false,
            waiter_dropped: false,
        }));
        EtwEventWaiter {
            shared: shared.clone(),
            cancelled: false,
            processor: Some(LentProcessor { shared }),
        }
    }
}

impl EtwEventWaiter {
    /// Creates a waiter that lends each event.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a waiter that queues copies of up to `event_buffer_count` events. With 0, each
    /// event is handed over directly, but the ETW callback still doesn't wait for it to be
    /// handled.
    pub fn new_owned_events(event_buffer_count: usize) -> EtwEventWaiterOwned {
        EtwEventWaiterOwned::new(event_buffer_count)
    }

    /// Like [`new`](Self::new), but the waiter gives up waiting for an event after `timeout`,
    /// returning [`EventOrTimeout::Timeout`].
    pub fn new_with_timeout(timeout: Duration) -> WithTimeout<Self> {
        WithTimeout::new(Self::new(), timeout)
    }

    /// Like [`new_owned_events`](Self::new_owned_events), but the waiter gives up waiting for an
    /// event after `timeout`, returning [`EventOrTimeout::Timeout`].
    pub fn new_owned_events_with_timeout(
        event_buffer_count: usize,
        timeout: Duration,
    ) -> WithTimeout<EtwEventWaiterOwned> {
        WithTimeout::new(Self::new_owned_events(event_buffer_count), timeout)
    }

    fn release_current(&mut self) {
        let mut state = self.shared.lock();
        if let Slot::Lent = state.slot {
            state.slot = Slot::Released(S_OK);
            self.shared.notify_all();
        }
    }

    // Waits for the next event, until ProcessTrace has completed or `deadline` passes. Once
    // cancelled, rejects events instead: ETW may already have been delivering one.
    fn receive(&mut self, deadline: Deadline) -> Received<*const EVENT_RECORD> {
        let mut state = self.shared.lock();
        loop {
            state.wait_while(deadline, |s| {
                !matches!(s.slot, Slot::Ready(_)) && !s.finished
            });
            match state.slot {
                Slot::Ready(_) if self.cancelled => {
                    state.slot = Slot::Released(E_CANCELLED);
                    self.shared.notify_all();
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

    #[cfg(feature = "futures")]
    fn try_receive(&mut self) -> Option<Received<EventPtr>> {
        let mut state = self.shared.lock();
        match state.slot {
            Slot::Ready(_) if self.cancelled => {
                state.slot = Slot::Released(E_CANCELLED);
                self.shared.notify_all();
                None
            }
            Slot::Ready(evt) => {
                state.slot = Slot::Lent;
                Some(Received::Event(EventPtr(evt)))
            }
            _ if state.finished => Some(Received::Finished),
            _ => None,
        }
    }

    // Async version of `receive`. Dropping the future before it completes is cancel-safe: the
    // slot only transitions to `Lent` on the poll that returns `Ready(Event(_))`.
    #[cfg(feature = "futures")]
    async fn receive_async(&mut self, timeout: Option<Duration>) -> Received<EventPtr> {
        // Spin briefly before suspending or arming a timer, since the ETW thread usually responds
        // within a microsecond.
        if let Some(received) = crate::consumer::lock::spin(|| self.try_receive()) {
            return received;
        }

        // A timeout that overflows `Instant` never expires.
        let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
        let mut delay: Option<futures_timer::Delay> = None;

        core::future::poll_fn(|cx| {
            {
                let mut state = self.shared.lock();
                match state.slot {
                    Slot::Ready(_) if self.cancelled => {
                        state.slot = Slot::Released(E_CANCELLED);
                        self.shared.notify_all();
                        register_waker(&mut state.waker, cx);
                    }
                    Slot::Ready(evt) => {
                        state.slot = Slot::Lent;
                        return Poll::Ready(Received::Event(EventPtr(evt)));
                    }
                    _ if state.finished => return Poll::Ready(Received::Finished),
                    _ => register_waker(&mut state.waker, cx),
                }
            }

            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Poll::Ready(Received::Timeout);
                }
                let delay = delay.get_or_insert_with(|| futures_timer::Delay::new(remaining));
                if Pin::new(delay).poll(cx).is_ready() {
                    return Poll::Ready(Received::Timeout);
                }
            }

            Poll::Pending
        })
        .await
    }
}

impl Drop for EtwEventWaiter {
    fn drop(&mut self) {
        // Releases a callback blocked on a lent event, which then stops the trace.
        self.shared.lock().waiter_dropped = true;
        self.shared.notify_all();
    }
}

impl Connect for EtwEventWaiter {
    fn take_processor(&mut self) -> impl EventProcessor + 'static + use<> {
        self.processor
            .take()
            .expect("the trace was already started")
    }
}

impl Next for EtwEventWaiter {
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EtwEventWaiter"))]
    fn next_timeout(&mut self, timeout: Option<Duration>) -> Option<EventOrTimeout<'_>> {
        // Requiring `&mut self` guarantees any previously returned event is no longer referenced.
        self.release_current();

        let evt = match self.receive(Deadline::after(timeout)) {
            Received::Event(evt) => evt,
            Received::Timeout => return Some(EventOrTimeout::Timeout),
            Received::Finished => return None,
        };

        // SAFETY: the ETW callback that owns this event is blocked until it is released, which
        // only happens in `release_current` (requires `&mut self`, ending this borrow) or when
        // `self` is dropped.
        Some(EventOrTimeout::Event(EventRecord::from_ref(unsafe {
            &*evt
        })))
    }
}

impl Wait for EtwEventWaiter {
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EtwEventWaiter"))]
    fn wait<F>(&mut self, timeout: Option<Duration>, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        self.release_current();

        let evt = match self.receive(Deadline::after(timeout)) {
            Received::Event(evt) => evt,
            Received::Timeout => {
                call_or_cancel(self, f, EventOrTimeout::Timeout, |waiter| {
                    waiter.cancelled = true;
                });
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
        if f(EventOrTimeout::Event(EventRecord::from_ref(unsafe {
            &*evt
        }))) {
            reply.hr = S_OK;
        }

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
        self.release_current();

        let evt = match self.receive_async(timeout).await {
            Received::Event(evt) => evt,
            Received::Timeout => {
                call_or_cancel(self, f, EventOrTimeout::Timeout, |waiter| {
                    waiter.cancelled = true;
                });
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
        if f(EventOrTimeout::Event(EventRecord::from_ref(unsafe {
            &*evt.0
        }))) {
            reply.hr = S_OK;
        }

        Ok(())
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
        self.shared.lock().slot = Slot::Released(self.hr);
        self.shared.notify_all();
    }
}

/// A lending async stream of ETW events. With the `futures` feature. Start the trace with
/// [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session), and read events with
/// [`EventIteratorAsync::next`](crate::consumer::EventIteratorAsync::next).
///
/// Each event borrows the stream mutably, and the ETW callback thread stays blocked until that
/// borrow ends. Holding an event across the next call to `next()` is therefore a compile error:
///
/// ```compile_fail
/// # use etw_helpers::consumer::{EtwEventAsyncStream, EventIteratorAsync};
/// # async fn f(stream: &mut EtwEventAsyncStream) {
/// let first = stream.next().await;
/// let second = stream.next().await; // error[E0499]: cannot borrow `*stream` as mutable more than once
/// drop(first);
/// # }
/// ```
///
/// Dropping the stream releases the current event and stops the trace.
#[cfg(feature = "futures")]
#[derive(Default)]
pub struct EtwEventAsyncStream {
    waiter: EtwEventWaiter,
}

#[cfg(feature = "futures")]
impl EtwEventAsyncStream {
    /// Creates a stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Like [`new`](Self::new), but the stream gives up waiting for an event after `timeout`,
    /// returning [`EventOrTimeout::Timeout`].
    pub fn new_with_timeout(timeout: Duration) -> WithTimeout<Self> {
        WithTimeout::new(Self::new(), timeout)
    }
}

#[cfg(feature = "futures")]
impl Connect for EtwEventAsyncStream {
    fn take_processor(&mut self) -> impl EventProcessor + 'static + use<> {
        self.waiter.take_processor()
    }
}

#[cfg(feature = "futures")]
impl NextAsync for EtwEventAsyncStream {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventAsyncStream", future = true)
    )]
    async fn next_timeout_async(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<EventOrTimeout<'_>> {
        // Requiring `&mut self` guarantees any previously returned event is no longer referenced.
        self.waiter.release_current();

        let evt = match self.waiter.receive_async(timeout).await {
            Received::Event(evt) => evt,
            Received::Timeout => return Some(EventOrTimeout::Timeout),
            Received::Finished => return None,
        };

        // SAFETY: the ETW callback that owns this event is blocked until it is released, which
        // only happens in `release_current` (requires `&mut self`, ending this borrow) or when
        // `self` is dropped.
        Some(EventOrTimeout::Event(EventRecord::from_ref(unsafe {
            &*evt.0
        })))
    }
}

struct OwnedState {
    queue: VecDeque<EventRecordOwned>,
    capacity: usize,
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    // The trace was cancelled (or the waiter dropped); the callback stops queueing events.
    cancelled: bool,
}

// Processor of an `EtwEventWaiterOwned`: copies each event into a bounded queue.
struct OwnedProcessor {
    shared: Arc<Lock<OwnedState>>,
}

impl EventProcessor for OwnedProcessor {
    fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error> {
        let evt = EventRecordOwned::from_raw(evt);

        let mut state = self.shared.lock();
        // Blocks while the queue is full.
        state.wait_while(Deadline::NEVER, |s| {
            s.queue.len() >= s.capacity.max(1) && !s.cancelled
        });
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }
        state.queue.push_back(evt);
        let capacity = state.capacity;
        self.shared.notify_all();
        if let Some(waker) = state.waker.take() {
            drop(state);
            waker.wake();
            if capacity != 0 {
                return Ok(());
            }
            state = self.shared.lock();
        }

        if capacity == 0 {
            // No buffering: hand the event over directly, without waiting for it to be handled.
            state.wait_while(Deadline::NEVER, |s| !s.queue.is_empty() && !s.cancelled);
            if state.cancelled {
                return Err(E_CANCELLED.into_error());
            }
        }

        Ok(())
    }
}

impl Drop for OwnedProcessor {
    fn drop(&mut self) {
        let waker = {
            let mut state = self.shared.lock();
            state.finished = true;
            self.shared.notify_all();
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Receives copies of ETW events from a trace. The ETW callback copies each event into a queue,
/// so ProcessTrace only waits while the queue is full. Create one with
/// [`EtwEventWaiter::new_owned_events`], and start the trace with
/// [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session).
///
/// Events are always [`EventRecord::Owned`]. Events queued before ProcessTrace completes are
/// still returned afterwards. Returning `false` from a `wait_for_single_event*` closure (or panicking
/// in it) stops the trace and discards any events still queued. Iterating the waiter by value
/// ([`IntoIterator`]) yields its events as an ordinary [`Iterator`]; with the `futures` feature,
/// [`IntoEventStream`](crate::consumer::IntoEventStream) yields them as a `futures_core::Stream`.
pub struct EtwEventWaiterOwned {
    shared: Arc<Lock<OwnedState>>,
    // Until the trace starts.
    processor: Option<OwnedProcessor>,
}

impl EtwEventWaiterOwned {
    /// Creates a waiter that queues up to `event_buffer_count` events. With 0, each event is
    /// handed over directly, but the ETW callback still doesn't wait for it to be handled.
    pub(crate) fn new(event_buffer_count: usize) -> Self {
        let shared = Arc::new(Lock::new(OwnedState {
            queue: VecDeque::with_capacity(event_buffer_count.max(1)),
            capacity: event_buffer_count,
            waker: None,
            finished: false,
            cancelled: false,
        }));
        EtwEventWaiterOwned {
            shared: shared.clone(),
            processor: Some(OwnedProcessor { shared }),
        }
    }

    // Waits for the next queued event, until ProcessTrace has completed or `deadline` passes.
    fn receive(&mut self, deadline: Deadline) -> Received<EventRecordOwned> {
        let mut state = self.shared.lock();
        state.wait_while(deadline, |s| s.queue.is_empty() && !s.finished);
        // Events queued before ProcessTrace completed are still delivered, unless cancelled.
        if let Some(evt) = state.queue.pop_front() {
            self.shared.notify_all(); // There is room in the queue again
            return Received::Event(evt);
        }
        if state.finished {
            Received::Finished
        } else {
            Received::Timeout
        }
    }

    #[cfg(feature = "futures")]
    fn try_pop(&self) -> Option<Received<EventRecordOwned>> {
        let mut state = self.shared.lock();
        if let Some(evt) = state.queue.pop_front() {
            self.shared.notify_all();
            return Some(Received::Event(evt));
        }
        if state.finished {
            return Some(Received::Finished);
        }
        None
    }

    #[cfg(feature = "futures")]
    async fn receive_async(&mut self, timeout: Option<Duration>) -> Received<EventRecordOwned> {
        if let Some(received) = crate::consumer::lock::spin(|| self.try_pop()) {
            return received;
        }

        // A timeout that overflows `Instant` never expires.
        let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
        let mut delay: Option<futures_timer::Delay> = None;

        core::future::poll_fn(|cx| {
            {
                let mut state = self.shared.lock();
                if let Some(evt) = state.queue.pop_front() {
                    self.shared.notify_all();
                    return Poll::Ready(Received::Event(evt));
                }
                if state.finished {
                    return Poll::Ready(Received::Finished);
                }
                register_waker(&mut state.waker, cx);
            }

            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Poll::Ready(Received::Timeout);
                }
                let delay = delay.get_or_insert_with(|| futures_timer::Delay::new(remaining));
                if Pin::new(delay).poll(cx).is_ready() {
                    return Poll::Ready(Received::Timeout);
                }
            }

            Poll::Pending
        })
        .await
    }

    // Stops queueing events, which fails the callback's pending or next event and so stops the
    // trace. Events still queued are discarded.
    fn cancel(&mut self) {
        let mut state = self.shared.lock();
        state.cancelled = true;
        state.queue.clear();
        self.shared.notify_all();
    }
}

impl Drop for EtwEventWaiterOwned {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Connect for EtwEventWaiterOwned {
    fn take_processor(&mut self) -> impl EventProcessor + 'static + use<> {
        self.processor
            .take()
            .expect("the trace was already started")
    }
}

impl NextOwned for EtwEventWaiterOwned {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterOwned")
    )]
    fn next_owned(&mut self, timeout: Option<Duration>) -> Option<EventOrTimeout<'static>> {
        // Once cancelled, the queue stays empty, so this waits for ProcessTrace to complete.
        match self.receive(Deadline::after(timeout)) {
            Received::Event(evt) => Some(EventOrTimeout::Event(EventRecord::Owned(evt))),
            Received::Timeout => Some(EventOrTimeout::Timeout),
            Received::Finished => None,
        }
    }
}

impl Wait for EtwEventWaiterOwned {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterOwned")
    )]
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

impl IntoIterator for EtwEventWaiterOwned {
    type Item = EventRecord<'static>;
    type IntoIter = OwnedIter<Self>;

    fn into_iter(self) -> OwnedIter<Self> {
        OwnedIter(self)
    }
}

#[cfg(feature = "futures")]
impl NextOwnedAsync for EtwEventWaiterOwned {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterOwned", future = true)
    )]
    async fn next_owned_async(
        &mut self,
        timeout: Option<Duration>,
    ) -> Option<EventOrTimeout<'static>> {
        match self.receive_async(timeout).await {
            Received::Event(evt) => Some(EventOrTimeout::Event(EventRecord::Owned(evt))),
            Received::Timeout => Some(EventOrTimeout::Timeout),
            Received::Finished => None,
        }
    }
}

#[cfg(feature = "futures")]
impl WaitAsync for EtwEventWaiterOwned {
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "EtwEventWaiterOwned", future = true)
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

#[cfg(feature = "futures")]
impl PollNextOwned for EtwEventWaiterOwned {
    fn poll_next_owned(&mut self, cx: &mut Context<'_>) -> Poll<Option<EventRecordOwned>> {
        let mut state = self.shared.lock();
        if let Some(evt) = state.queue.pop_front() {
            self.shared.notify_all();
            return Poll::Ready(Some(evt));
        }
        if state.finished {
            return Poll::Ready(None);
        }
        register_waker(&mut state.waker, cx);
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    crate::consumer::shared_tests::lent_waiter_tests!("Raw", iterate; timed: timed_next);
    crate::consumer::shared_tests::owned_waiter_tests!("Raw");
    #[cfg(feature = "futures")]
    crate::consumer::shared_tests::async_lent_waiter_tests!("Raw");
    #[cfg(feature = "futures")]
    crate::consumer::shared_tests::async_owned_waiter_tests!("Raw");
    #[cfg(feature = "futures")]
    crate::consumer::shared_tests::stream_tests!("RawStream");

    // Compile-time check: the async waits and streams are `Send`, so they work on
    // multi-threaded executors.
    #[cfg(feature = "futures")]
    #[allow(dead_code)]
    fn async_is_send(
        waiter: &mut crate::consumer::EtwEventWaiter,
        owned: crate::consumer::EtwEventWaiterOwned,
    ) -> (impl Send + '_, impl Send) {
        (
            crate::consumer::EventWaiterAsync::wait_for_single_event_async(waiter, |_| true),
            crate::consumer::IntoEventStream::into_stream(owned),
        )
    }

    // Compile-time check: a trace and its stream are `Send`, too.
    #[cfg(feature = "futures")]
    #[allow(dead_code)]
    fn trace_is_send(
        trace: crate::consumer::EventTrace<crate::consumer::EtwEventWaiterOwned>,
    ) -> impl Send {
        crate::consumer::IntoEventStream::into_stream(trace)
    }
}
