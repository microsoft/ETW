//! How events get from the ETW callback to a trace's reader: each channel here is an
//! [`EventProcessor`], which runs on the ProcessTrace thread, and the receiver it delivers to. They
//! synchronize through a [`Lock`], with an `Option<Waker>` for async readers.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use windows_sys::Win32::System::Diagnostics::Etw::EVENT_RECORD;

use crate::consumer::event_record::EventRecord;
use crate::consumer::lock::{Guard, Lock, spin};
use crate::consumer::processtrace::EventProcessor;
use crate::error::{E_CANCELLED, IntoError};

pub(crate) enum Received<T> {
    Event(T),
    /// ProcessTrace has completed, and there are no more events.
    Finished,
    Timeout,
}

trait WaitState {
    fn mark_finished(&mut self);
    fn waker_mut(&mut self) -> &mut Option<Waker>;
}

fn finish_and_wake<S: WaitState>(shared: &Lock<S>) {
    let mut state = shared.lock();
    state.mark_finished();
    let waker = state.waker_mut().take();
    state.unlock_and_notify_all();
    if let Some(waker) = waker {
        let _ = wake_waker(waker);
    }
}

fn register_waker(slot: &mut Option<Waker>, cx: &Context<'_>) -> Option<Waker> {
    match slot {
        Some(w) if w.will_wake(cx.waker()) => None,
        slot => slot.replace(cx.waker().clone()),
    }
}

// A panicking `Waker` (or a panic payload whose `Drop` panics) must not unwind across ETW's
// `extern "system"` callback (which aborts the process) or skip waiting for a lent event to be
// released. Returns `true` if `wake()` panicked.
fn wake_waker(waker: Waker) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || waker.wake())) {
        Ok(()) => false,
        Err(payload) => {
            if let Err(double_panic) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload)))
            {
                std::mem::forget(double_panic);
            }
            true
        }
    }
}

struct ClearWaker<'a, S: WaitState> {
    shared: &'a Lock<S>,
    registered: bool,
}

impl<S: WaitState> Drop for ClearWaker<'_, S> {
    fn drop(&mut self) {
        if self.registered {
            let waker = self.shared.lock().waker_mut().take();
            drop(waker);
        }
    }
}

// Polls `shared` with `try_take` under the lock, registering the task's waker while it's pending.
// Wakers are user code, so stale ones are dropped after unlocking.
fn poll_receive<S: WaitState, T>(
    shared: &Lock<S>,
    cx: &Context<'_>,
    try_take: impl FnOnce(&mut Guard<'_, S>) -> Poll<T>,
) -> Poll<T> {
    let mut state = shared.lock();
    let received = try_take(&mut state);
    let stale_waker = if received.is_ready() {
        state.waker_mut().take()
    } else {
        register_waker(state.waker_mut(), cx)
    };
    drop(state);
    drop(stale_waker);
    received
}

// Waits until `try_take` is ready, spinning briefly before suspending. Dropping the future
// unregisters its waker, and loses nothing: `try_take` only takes an event on the poll that
// completes the future.
async fn receive_async<S: WaitState, T>(
    shared: &Lock<S>,
    mut try_take: impl FnMut(&mut Guard<'_, S>) -> Poll<T>,
) -> T {
    let received = spin(|| match try_take(&mut shared.lock()) {
        Poll::Ready(received) => Some(received),
        Poll::Pending => None,
    });
    if let Some(received) = received {
        return received;
    }

    let mut waker_guard = ClearWaker {
        shared,
        registered: false,
    };
    poll_fn(|cx| {
        waker_guard.registered = true;
        let received = poll_receive(shared, cx, &mut try_take);
        waker_guard.registered = received.is_pending();
        received
    })
    .await
}

#[derive(Clone, Copy)]
struct EventPtr(*const EVENT_RECORD);

// SAFETY: only dereferenced by the receiver while the ETW callback owning the record is blocked.
unsafe impl Send for EventPtr {}

enum Slot {
    Empty,
    // The ETW callback has published this event and is blocked until it is released.
    Ready(EventPtr),
    // The event has been handed to the reader; the ETW callback is still blocked.
    Lent,
    // The reader is done with the event; the ETW callback can return.
    Released,
}

struct LentState {
    slot: Slot,
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    // The trace was stopped or dropped; callbacks stop delivering events immediately.
    cancelled: bool,
}

impl WaitState for LentState {
    fn mark_finished(&mut self) {
        self.finished = true;
    }

    fn waker_mut(&mut self) -> &mut Option<Waker> {
        &mut self.waker
    }
}

/// Lends each event to the receiver, blocking the ETW callback until it's released.
pub(crate) struct LentProcessor {
    shared: Arc<Lock<LentState>>,
}

impl EventProcessor for LentProcessor {
    fn on_event(&self, evt: EventRecord<'_>) -> Result<(), crate::Error> {
        let evt = evt.as_raw().expect("ETW delivers borrowed events");

        let mut state = self.shared.lock();
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }
        state.slot = Slot::Ready(EventPtr(evt));
        if let Some(waker) = state.waker.take() {
            state.unlock_and_notify_one();
            let wake_panicked = wake_waker(waker);
            state = self.shared.lock();
            // If waking failed and nobody took the event while the lock was released, reclaim the
            // slot and cancel rather than blocking indefinitely with a dead task. If the receiver
            // already transitioned the slot to `Lent`, fall through to `wait_while` so the pointer
            // stays valid until released.
            if wake_panicked && matches!(state.slot, Slot::Ready(_)) {
                state.slot = Slot::Empty;
                return Err(E_CANCELLED.into_error());
            }
        } else {
            state.notify_one();
        }

        // `evt` is only valid until this callback returns, so wait for the receiver to release it.
        state.wait_while(None, |s| matches!(s.slot, Slot::Ready(_) | Slot::Lent));
        match std::mem::replace(&mut state.slot, Slot::Empty) {
            Slot::Released => Ok(()),
            // Cancelled.
            _ => Err(E_CANCELLED.into_error()),
        }
    }
}

impl Drop for LentProcessor {
    fn drop(&mut self) {
        finish_and_wake(&self.shared);
    }
}

/// Receives events lent by a [`LentProcessor`]. Each event borrows the receiver mutably, and is
/// released by the next call or by dropping the receiver.
pub(crate) struct LentReceiver {
    shared: Arc<Lock<LentState>>,
    // Whether the last event returned hasn't been released yet.
    lent: bool,
}

pub(crate) fn lent_channel() -> (LentReceiver, LentProcessor) {
    let shared = Arc::new(Lock::new(LentState {
        slot: Slot::Empty,
        waker: None,
        finished: false,
        cancelled: false,
    }));
    (
        LentReceiver {
            shared: shared.clone(),
            lent: false,
        },
        LentProcessor { shared },
    )
}

// Lets the ETW callback return from the last event returned, if it hasn't yet.
fn release_lent(lent: &mut bool, state: &mut Guard<'_, LentState>) {
    if std::mem::take(lent) && matches!(state.slot, Slot::Lent) {
        state.slot = Slot::Released;
        state.notify_one();
    }
}

// Takes the published event, if there is one, or `None` once ProcessTrace has completed.
fn try_lend(lent: &mut bool, state: &mut LentState) -> Poll<Option<EventPtr>> {
    match state.slot {
        Slot::Ready(evt) => {
            state.slot = Slot::Lent;
            *lent = true;
            Poll::Ready(Some(evt))
        }
        _ if state.finished => Poll::Ready(None),
        _ => Poll::Pending,
    }
}

impl LentReceiver {
    /// Releases the last event returned, and waits for the next one.
    pub(crate) fn receive(&mut self, timeout: Option<Duration>) -> Received<EventRecord<'_>> {
        let mut state = self.shared.lock();
        release_lent(&mut self.lent, &mut state);
        state.wait_while(timeout, |s| {
            !matches!(s.slot, Slot::Ready(_)) && !s.finished
        });
        match try_lend(&mut self.lent, &mut state) {
            // SAFETY: the slot is `Lent`, so the ETW callback that owns this event is blocked until
            // the event is released, which takes another `&mut self`.
            Poll::Ready(Some(evt)) => Received::Event(unsafe { EventRecord::from_ref(&*evt.0) }),
            Poll::Ready(None) => Received::Finished,
            Poll::Pending => Received::Timeout,
        }
    }

    /// Async version of [`receive`](Self::receive); returns `None` once finished.
    pub(crate) async fn receive_async(&mut self) -> Option<EventRecord<'_>> {
        let lent = &mut self.lent;
        let evt = receive_async(&self.shared, |state| {
            release_lent(lent, state);
            try_lend(lent, state)
        })
        .await?;
        // SAFETY: as in `receive`.
        Some(unsafe { EventRecord::from_ref(&*evt.0) })
    }

    /// Rejects any current and future events, unblocking the ETW callback.
    pub(crate) fn cancel(&mut self) {
        self.lent = false;
        let mut state = self.shared.lock();
        state.cancelled = true;
        if matches!(state.slot, Slot::Ready(_) | Slot::Lent) {
            state.slot = Slot::Empty;
        }
        let stale_waker = state.waker.take();
        state.unlock_and_notify_all();
        drop(stale_waker);
    }
}

impl Drop for LentReceiver {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct OwnedState {
    queue: VecDeque<EventRecord<'static>>,
    capacity: usize,
    waker: Option<Waker>,
    // ProcessTrace has completed (the processor was dropped).
    finished: bool,
    // The trace was stopped or dropped; the callback stops queueing events.
    cancelled: bool,
}

impl WaitState for OwnedState {
    fn mark_finished(&mut self) {
        self.finished = true;
    }

    fn waker_mut(&mut self) -> &mut Option<Waker> {
        &mut self.waker
    }
}

/// Copies each event into a bounded queue, blocking the ETW callback only while it's full.
pub(crate) struct OwnedProcessor {
    shared: Arc<Lock<OwnedState>>,
}

impl EventProcessor for OwnedProcessor {
    fn on_event(&self, evt: EventRecord<'_>) -> Result<(), crate::Error> {
        let evt = evt.into_owned();

        let mut state = self.shared.lock();
        // Blocks while the queue is full.
        state.wait_while(None, |s| s.queue.len() >= s.capacity.max(1) && !s.cancelled);
        if state.cancelled {
            return Err(E_CANCELLED.into_error());
        }
        state.queue.push_back(evt);
        let unbuffered = state.capacity == 0;
        let waker = state.waker.take();
        state.unlock_and_notify_one();
        if let Some(waker) = waker {
            let _ = wake_waker(waker);
        }

        if unbuffered {
            // Hand the event over directly, without waiting for it to be handled.
            let mut state = self.shared.lock();
            state.wait_while(None, |s| !s.queue.is_empty() && !s.cancelled);
            if state.cancelled {
                return Err(E_CANCELLED.into_error());
            }
        }
        Ok(())
    }
}

impl Drop for OwnedProcessor {
    fn drop(&mut self) {
        finish_and_wake(&self.shared);
    }
}

/// Receives the events queued by an [`OwnedProcessor`].
pub(crate) struct OwnedReceiver {
    shared: Arc<Lock<OwnedState>>,
    // Events already taken from the queue, to return before taking any more. Taking the whole queue
    // at once saves locking, and waking a callback blocked on a full queue, for every event.
    batch: VecDeque<EventRecord<'static>>,
}

pub(crate) fn owned_channel(capacity: usize) -> (OwnedReceiver, OwnedProcessor) {
    // A very large queue is only allocated as it fills up.
    let preallocated = capacity.clamp(1, 4096);
    let shared = Arc::new(Lock::new(OwnedState {
        queue: VecDeque::with_capacity(preallocated),
        capacity,
        waker: None,
        finished: false,
        cancelled: false,
    }));
    (
        OwnedReceiver {
            shared: shared.clone(),
            batch: VecDeque::with_capacity(preallocated),
        },
        OwnedProcessor { shared },
    )
}

// Moves every queued event into `batch`, which must be empty, and returns the first, or `None` once
// ProcessTrace has completed. Swapping the queue with `batch` reuses their allocations.
fn try_take_batch(
    batch: &mut VecDeque<EventRecord<'static>>,
    state: &mut Guard<'_, OwnedState>,
) -> Poll<Option<EventRecord<'static>>> {
    debug_assert!(batch.is_empty());
    std::mem::swap(&mut state.queue, batch);
    match batch.pop_front() {
        Some(evt) => {
            state.notify_one(); // There is room in the queue again
            Poll::Ready(Some(evt))
        }
        None if state.finished => Poll::Ready(None),
        None => Poll::Pending,
    }
}

impl OwnedReceiver {
    pub(crate) fn receive(&mut self, timeout: Option<Duration>) -> Received<EventRecord<'static>> {
        if let Some(evt) = self.batch.pop_front() {
            return Received::Event(evt);
        }
        let mut state = self.shared.lock();
        state.wait_while(timeout, |s| s.queue.is_empty() && !s.finished);
        match try_take_batch(&mut self.batch, &mut state) {
            Poll::Ready(Some(evt)) => Received::Event(evt),
            Poll::Ready(None) => Received::Finished,
            Poll::Pending => Received::Timeout,
        }
    }

    /// Async version of [`receive`](Self::receive); returns `None` once finished.
    pub(crate) async fn receive_async(&mut self) -> Option<EventRecord<'static>> {
        if let Some(evt) = self.batch.pop_front() {
            return Some(evt);
        }
        let batch = &mut self.batch;
        receive_async(&self.shared, |state| try_take_batch(batch, state)).await
    }

    #[cfg(feature = "futures")]
    pub(crate) fn poll_receive(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<EventRecord<'static>>> {
        if let Some(evt) = self.batch.pop_front() {
            return Poll::Ready(Some(evt));
        }
        let batch = &mut self.batch;
        poll_receive(&self.shared, cx, |state| try_take_batch(batch, state))
    }

    /// Discards queued events and rejects future ones, unblocking the ETW callback. Does nothing
    /// once ProcessTrace has completed, so events queued before then can still be received.
    pub(crate) fn cancel(&mut self) {
        let mut state = self.shared.lock();
        if state.finished {
            return;
        }
        state.cancelled = true;
        let discarded = std::mem::take(&mut state.queue);
        let stale_waker = state.waker.take();
        state.unlock_and_notify_all();
        self.batch.clear();
        drop(discarded);
        drop(stale_waker);
    }
}

impl Drop for OwnedReceiver {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::task::Wake;

    use super::*;

    fn deliver(processor: &impl EventProcessor, keyword: u64) -> Result<(), crate::Error> {
        let mut record = EVENT_RECORD::default();
        record.EventHeader.EventDescriptor.Keyword = keyword;
        // SAFETY: the record has no buffers.
        processor.on_event(unsafe { EventRecord::from_ref(&record) })
    }

    fn drain(receiver: &mut OwnedReceiver) -> Vec<u64> {
        std::iter::from_fn(|| match receiver.receive(None) {
            Received::Event(evt) => Some(evt.keyword()),
            _ => None,
        })
        .collect()
    }

    // Cancelling while the slot is empty must reject a racing callback immediately rather than
    // letting it publish an event and block indefinitely.
    #[test]
    fn lent_cancel_before_publish_rejects_callback() {
        let (mut receiver, processor) = lent_channel();
        receiver.cancel();
        assert_eq!(deliver(&processor, 0).unwrap_err().code(), E_CANCELLED);
        assert!(matches!(receiver.shared.lock().slot, Slot::Empty));
    }

    // Events already taken from the queue come before ones queued since, and are kept or discarded
    // along with them when the trace is stopped after or before completing.
    #[test]
    fn owned_batch_is_ordered_and_follows_cancel() {
        for cancel_before_complete in [false, true] {
            let (mut receiver, processor) = owned_channel(3);
            (0..3).for_each(|keyword| deliver(&processor, keyword).unwrap());
            assert!(matches!(receiver.receive(None), Received::Event(_)));
            (3..6).for_each(|keyword| deliver(&processor, keyword).unwrap());

            if cancel_before_complete {
                receiver.cancel();
                drop(processor);
                assert!(drain(&mut receiver).is_empty());
            } else {
                drop(processor);
                receiver.cancel();
                assert_eq!(drain(&mut receiver), [1, 2, 3, 4, 5]);
            }
        }
    }

    // A panicking `Waker` (including one whose panic payload panics on `Drop`) must neither unwind
    // out of `on_event` nor leave a dangling pointer in `Slot::Ready`, and dropping a pending future
    // must unregister its `Waker`.
    #[test]
    fn panicking_and_cancelled_wakers_are_safe() {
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

        let wake = Arc::new(PanickingWake);
        let waker = Waker::from(wake.clone());
        let mut cx = Context::from_waker(&waker);

        let (mut receiver, processor) = lent_channel();
        {
            let mut fut = pin!(receiver.receive_async());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert_eq!(deliver(&processor, 0).unwrap_err().code(), E_CANCELLED);
        }
        assert!(matches!(receiver.shared.lock().slot, Slot::Empty));

        let (mut receiver, _processor) = lent_channel();
        let shared = receiver.shared.clone();
        {
            let mut fut = pin!(receiver.receive_async());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            assert!(shared.lock().waker.is_some());
        }
        assert!(shared.lock().waker.is_none());

        let (mut receiver, processor) = owned_channel(4);
        {
            let mut fut = pin!(receiver.receive_async());
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            deliver(&processor, 0).unwrap();
        }
        assert!(receiver.shared.lock().waker.is_none());

        // Only `wake` and `waker` are left.
        assert_eq!(Arc::strong_count(&wake), 2);
    }
}
