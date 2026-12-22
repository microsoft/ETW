use core::future::Future;
use core::time::Duration;

#[cfg(feature = "futures")]
use crate::consumer::event_waiter::IntoEventStream;
use crate::consumer::event_waiter::sealed::{Connect, SealedToken};
use crate::consumer::event_waiter::{
    EventIterator, EventIteratorAsync, EventOrTimeout, EventWaiter, EventWaiterAsync,
};
use crate::consumer::processtrace::ProcessTraceThread;
use crate::error::{E_TRACE_FINISHED, E_UNEXPECTED};

/// A trace being processed on a background thread, delivering its events to the consumer `C`.
///
/// Created by [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`EventConsumer::from_session`](crate::consumer::EventConsumer::from_session). It implements the same
/// consumer traits as `C` ([`EventWaiter`], [`EventWaiterAsync`], [`EventIterator`],
/// [`EventIteratorAsync`], [`IntoIterator`] and `IntoEventStream`), forwarding to `C`.
///
/// Dropping it drops the consumer (releasing any lent event) and then stops the trace, without
/// waiting for the background thread. Call [`stop_and_wait`](Self::stop_and_wait) to wait for it
/// and get ProcessTrace's result.
pub struct EventTrace<C> {
    // Declared first, so it's dropped first: the trace can't stop while an event is lent.
    consumer: C,
    thread: ProcessTraceThread,
}

impl<C> EventTrace<C> {
    pub(crate) fn new(consumer: C, thread: ProcessTraceThread) -> Self {
        EventTrace { consumer, thread }
    }

    /// Stops the trace without waiting for the background thread. A log file's remaining events
    /// aren't delivered, and any callback currently waiting on the consumer is unblocked so
    /// ProcessTrace can exit immediately; for a real-time session, events already buffered still
    /// are. Either way, the consumer then reports the end of the trace as usual. Does nothing if
    /// the trace has already stopped.
    pub fn stop(&mut self)
    where
        C: Connect,
    {
        if self.thread.result().is_some() {
            return;
        }
        if self.thread.is_file() {
            self.consumer.cancel(SealedToken::new());
        }
        self.thread.stop();
    }

    // Waits up to `timeout` for ProcessTrace to return, and returns its result.
    #[cfg(test)]
    pub(crate) fn wait_finished(&self, timeout: Duration) -> Option<windows_sys::core::HRESULT> {
        self.thread.wait_result(timeout)
    }
    /// Drops the consumer (releasing any lent event), stops the trace, and waits for the
    /// background thread to exit.
    ///
    /// Returns ProcessTrace's result: `Ok` once a log file has been read to the end, or the error
    /// that stopped ProcessTrace (`ERROR_CANCELLED` if this stopped it before the end of a log file).
    /// Returns `E_UNEXPECTED` if the background thread panicked.
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        stop_and_wait(self.consumer, self.thread)
    }
}

// Drops `consumer`, which unblocks any callback waiting on it, before waiting for the thread.
fn stop_and_wait<C>(consumer: C, mut thread: ProcessTraceThread) -> Result<(), crate::Error> {
    drop(consumer);
    thread
        .stop_and_get_thread()?
        .join()
        .unwrap_or_else(|_| Err(crate::Error::from_hresult(E_UNEXPECTED)))
}

// Replaces the consumer's report that ProcessTrace has completed with ProcessTrace's result,
// which was recorded before the consumer could see the trace end.
fn trace_result(
    thread: &ProcessTraceThread,
    result: Result<(), crate::Error>,
) -> Result<(), crate::Error> {
    result.map_err(|err| {
        if err.code() == E_TRACE_FINISHED {
            crate::Error::from_hresult(thread.result().unwrap_or(E_UNEXPECTED))
        } else {
            err
        }
    })
}

// Calls a `wait_for_single_event*` closure, stopping the trace when it returns `false` or panics.
//
// An owned-event processor may already be idle, with no callback left to notice that the waiter
// cancelled, and a lent waiter's closure may have received a timeout rather than an event to
// reject, so the trace is stopped here. When a lent waiter rejects an event this is redundant
// but harmless: cancelling is idempotent.
fn cancel_on_false<T>(thread: &ProcessTraceThread, f: impl FnOnce(T) -> bool, arg: T) -> bool {
    let mut guard = CancelGuard {
        thread,
        armed: true,
    };
    let keep_going = f(arg);
    guard.armed = !keep_going;
    keep_going
}

// Stops the trace when dropped while armed: when the closure returned `false`, or unwound.
struct CancelGuard<'a> {
    thread: &'a ProcessTraceThread,
    armed: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.thread.cancel();
        }
    }
}

/// Once ProcessTrace has completed, waiting fails with ProcessTrace's result (code `S_OK` once a
/// log file has been read to the end).
impl<C: EventWaiter> EventWaiter for EventTrace<C> {
    type Event<'a> = C::Event<'a>;

    fn wait_for_single_event<F>(&mut self, f: F) -> Result<(), crate::Error>
    where
        F: FnOnce(C::Event<'_>) -> bool,
    {
        let thread = &self.thread;
        trace_result(
            thread,
            self.consumer
                .wait_for_single_event(move |evt| cancel_on_false(thread, f, evt)),
        )
    }

    fn wait_for_single_event_timeout<F>(
        &mut self,
        timeout: Duration,
        f: F,
    ) -> Result<(), crate::Error>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let thread = &self.thread;
        trace_result(
            thread,
            self.consumer
                .wait_for_single_event_timeout(timeout, move |evt| cancel_on_false(thread, f, evt)),
        )
    }
}

/// Once ProcessTrace has completed, waiting fails with ProcessTrace's result (code `S_OK` once a
/// log file has been read to the end).
impl<C: EventWaiterAsync> EventWaiterAsync for EventTrace<C> {
    type Event<'a> = C::Event<'a>;

    fn wait_for_single_event_async<F>(
        &mut self,
        f: F,
    ) -> impl Future<Output = Result<(), crate::Error>>
    where
        F: FnOnce(C::Event<'_>) -> bool,
    {
        let thread = &self.thread;
        let waited = self
            .consumer
            .wait_for_single_event_async(move |evt| cancel_on_false(thread, f, evt));
        async move { trace_result(thread, waited.await) }
    }

    fn wait_for_single_event_async_timeout<F>(
        &mut self,
        timeout: Duration,
        f: F,
    ) -> impl Future<Output = Result<(), crate::Error>>
    where
        F: FnOnce(EventOrTimeout<'_>) -> bool,
    {
        let thread = &self.thread;
        let waited = self
            .consumer
            .wait_for_single_event_async_timeout(timeout, move |evt| {
                cancel_on_false(thread, f, evt)
            });
        async move { trace_result(thread, waited.await) }
    }
}

impl<C: EventIterator> EventIterator for EventTrace<C> {
    type Item<'a>
        = C::Item<'a>
    where
        C: 'a;

    fn next(&mut self) -> Option<C::Item<'_>> {
        EventIterator::next(&mut self.consumer)
    }
}

impl<C: EventIteratorAsync> EventIteratorAsync for EventTrace<C> {
    type Item<'a>
        = C::Item<'a>
    where
        C: 'a;

    fn next_async(&mut self) -> impl Future<Output = Option<C::Item<'_>>> {
        EventIteratorAsync::next_async(&mut self.consumer)
    }
}
impl<C: IntoIterator> IntoIterator for EventTrace<C> {
    type Item = C::Item;
    type IntoIter = EventTraceIntoIter<C::IntoIter>;

    fn into_iter(self) -> Self::IntoIter {
        EventTraceIntoIter {
            iter: self.consumer.into_iter(),
            thread: self.thread,
        }
    }
}

/// An [`Iterator`] over the events of an [`EventTrace`], returned by its
/// [`into_iter`](IntoIterator::into_iter). Dropping it stops the trace.
///
/// The iterator also ends if the trace fails, for example because the session doesn't exist. To find
/// out, iterate by reference and then call [`stop_and_wait`](Self::stop_and_wait):
///
/// ```no_run
/// use etw_helpers::consumer::{EtwEventWaiter, EventConsumer};
///
/// let mut events = EventConsumer::from_session("my-session", EtwEventWaiter::new(1024))?.into_iter();
/// for evt in &mut events {
///     println!("event {}", evt.get_event_header().EventDescriptor.Id);
/// }
/// events.stop_and_wait()?;
/// # Ok::<(), etw_helpers::Error>(())
/// ```
pub struct EventTraceIntoIter<I> {
    // Declared first, so it's dropped before the trace is stopped.
    iter: I,
    thread: ProcessTraceThread,
}

impl<I> EventTraceIntoIter<I> {
    /// Stops the trace, discarding any remaining events, and waits for the background thread to
    /// exit. Returns ProcessTrace's result, like [`EventTrace::stop_and_wait`].
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        stop_and_wait(self.iter, self.thread)
    }
}

impl<I: Iterator> Iterator for EventTraceIntoIter<I> {
    type Item = I::Item;

    fn next(&mut self) -> Option<I::Item> {
        self.iter.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.iter.size_hint()
    }
}

#[cfg(feature = "futures")]
impl<C: IntoEventStream> IntoEventStream for EventTrace<C> {
    type Item = C::Item;
    type Stream = EventTraceStream<C::Stream>;

    /// The stream owns the trace, and dropping it stops the trace.
    fn into_stream(self) -> Self::Stream {
        EventTraceStream {
            stream: self.consumer.into_stream(),
            thread: self.thread,
        }
    }
}

/// A [`Stream`](futures_core::Stream) over the events of an [`EventTrace`], returned by its
/// [`into_stream`](IntoEventStream::into_stream). Dropping it stops the trace.
///
/// The stream also ends if the trace fails, for example because the session doesn't exist. To find
/// out, call [`stop_and_wait`](Self::stop_and_wait) once it has ended.
#[cfg(feature = "futures")]
pub struct EventTraceStream<S> {
    // Declared first, so it's dropped before the trace is stopped.
    stream: S,
    thread: ProcessTraceThread,
}

#[cfg(feature = "futures")]
impl<S> EventTraceStream<S> {
    /// Stops the trace, discarding any remaining events, and waits for the background thread to
    /// exit. Returns ProcessTrace's result, like [`EventTrace::stop_and_wait`].
    ///
    /// This blocks, but only briefly once the stream has ended.
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        stop_and_wait(self.stream, self.thread)
    }
}

#[cfg(feature = "futures")]
impl<S: futures_core::Stream> futures_core::Stream for EventTraceStream<S> {
    type Item = S::Item;

    fn poll_next(
        self: core::pin::Pin<&mut Self>,
        cx: &mut core::task::Context<'_>,
    ) -> core::task::Poll<Option<S::Item>> {
        // SAFETY: structural pin projection to `stream`; `EventTraceStream` never moves `stream`
        // after pinning and has no custom `Drop` that could move it.
        let stream = unsafe { self.map_unchecked_mut(|s| &mut s.stream) };
        stream.poll_next(cx)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.stream.size_hint()
    }
}
