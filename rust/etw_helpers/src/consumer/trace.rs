use std::time::Duration;

use crate::consumer::event_record::EventRecord;
use crate::consumer::processtrace::{EventProcessor, ProcessTraceHandle, ProcessTraceThread};
use crate::consumer::receiver::{
    LentReceiver, OwnedReceiver, Received, lent_channel, owned_channel,
};
use crate::error::E_UNEXPECTED;

/// What [`Trace::next_timeout`] and [`BorrowedTrace::next_timeout`] return: the next event, or
/// [`Timeout`](Self::Timeout) if none arrived in time.
#[derive(Debug)]
pub enum EventOrTimeout<'a> {
    /// The next event.
    Event(EventRecord<'a>),
    /// No event arrived within the timeout. The trace is still running, so call `next_timeout` again
    /// for later events.
    Timeout,
}

/// Configures and opens a trace. Created by [`Trace::from_file`], [`Trace::from_session`] and
/// [`Session::connect_realtime`](crate::controller::Session::connect_realtime).
///
/// Nothing is opened until one of the `begin_processing` methods is called. They all process the trace
/// on a background thread, and return without waiting for any events.
#[derive(Clone, Debug)]
#[must_use = "a trace isn't opened until it begins processing"]
pub struct TraceBuilder {
    // An error from finding the source is reported when the trace is opened.
    name: Result<String, crate::Error>,
    is_file: bool,
    buffer_count: usize,
}

impl TraceBuilder {
    pub(crate) fn new(name: Result<String, crate::Error>, is_file: bool) -> Self {
        TraceBuilder {
            name,
            is_file,
            buffer_count: 1024,
        }
    }

    /// Sets how many events [`begin_processing`](Self::begin_processing) queues. Defaults to 1024.
    ///
    /// The background thread waits while the queue is full. The trace takes all the queued events
    /// at once, so up to `event_count` more can be queued while it returns those. With 0, each
    /// event is handed over directly, but the background thread still doesn't wait for it to be
    /// handled.
    pub fn buffer_count(mut self, event_count: usize) -> Self {
        self.buffer_count = event_count;
        self
    }

    /// Opens the trace and starts processing it on a background thread, queueing copies of its
    /// events.
    ///
    /// Fails if a log file can't be opened. A session that doesn't exist is only reported by the
    /// first call to get an event, because that's when ETW finds out.
    pub fn begin_processing(self) -> Result<Trace, crate::Error> {
        let (receiver, processor) = owned_channel(self.buffer_count);
        Ok(Trace {
            receiver,
            thread: Thread::new(self.process(processor)?),
        })
    }

    /// Like [`begin_processing`](Self::begin_processing), but lends each event straight from the ETW buffer instead of
    /// copying it, which blocks the background thread until you move on to the next one. See
    /// [`BorrowedTrace`] for when that's worthwhile. No events are queued, so
    /// [`buffer_count`](Self::buffer_count) has no effect.
    pub fn begin_processing_borrowed(self) -> Result<BorrowedTrace, crate::Error> {
        let (receiver, processor) = lent_channel();
        Ok(BorrowedTrace {
            receiver,
            thread: Thread::new(self.process(processor)?),
        })
    }

    /// Opens the trace and starts processing it on a background thread, which calls `processor` for
    /// each event. Use this to handle events directly on that thread; otherwise,
    /// [`begin_processing`](Self::begin_processing) is simpler. No events are queued, so [`buffer_count`](Self::buffer_count) has no effect.
    ///
    /// Fails if a log file can't be opened. A session that doesn't exist is only reported when the
    /// trace ends, straight away, because that's when ETW finds out.
    pub fn begin_processing_with(
        self,
        processor: impl EventProcessor + 'static,
    ) -> Result<ProcessorTrace, crate::Error> {
        Ok(ProcessorTrace {
            thread: self.process(processor)?,
        })
    }

    fn process(
        &self,
        processor: impl EventProcessor + 'static,
    ) -> Result<ProcessTraceThread, crate::Error> {
        ProcessTraceHandle::open(
            self.name.as_ref().map_err(|err| *err)?,
            self.is_file,
            processor,
        )?
        .process_trace()
    }
}

// The ProcessTrace thread, and whether its error has been returned to the caller.
struct Thread {
    thread: ProcessTraceThread,
    error_returned: bool,
}

impl Thread {
    fn new(thread: ProcessTraceThread) -> Self {
        Thread {
            thread,
            error_returned: false,
        }
    }

    // What to return once there are no more events: ProcessTrace's error the first time, so that it
    // can't be missed, and then the end of the trace, so that loops which ignore errors end.
    fn end_of_trace<T>(&mut self) -> Result<Option<T>, crate::Error> {
        if !self.error_returned {
            // The result is recorded before the receiver can see the trace end.
            let result = self.thread.result().unwrap_or(Err(unexpected()));
            self.error_returned = result.is_err();
            result?;
        }
        Ok(None)
    }

    // Stops the trace. `cancel` must cancel the receiver, which discards its events.
    fn stop(&self, cancel: impl FnOnce()) {
        if self.thread.result().is_some() {
            return;
        }
        // First, so that the callback failing once `cancel` is called counts as being stopped.
        self.thread.stop();
        if self.thread.is_file() {
            cancel();
        }
    }

    // Dropping `receiver` unblocks any callback waiting on it, so the thread can exit.
    fn stop_and_wait<R>(mut self, receiver: R) -> Result<(), crate::Error> {
        self.thread.stop();
        drop(receiver);
        self.thread.wait()
    }
}

fn unexpected() -> crate::Error {
    crate::Error::from_hresult(E_UNEXPECTED)
}

/// A log file or real-time session being read on a background thread, which queues copies of its
/// events.
///
/// Loop over it to get its events, or call [`next`](Self::next):
///
/// ```no_run
/// use etw_helpers::consumer::Trace;
///
/// let mut trace = Trace::from_file("sample.etl").begin_processing()?;
/// while let Some(evt) = trace.next()? {
///     println!("event {}", evt.id());
/// }
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// A trace ends when its log file has been read to the end, its session stops, or you
/// [`stop`](Self::stop) it. If it ends for any other reason, the next call returns the error, once.
///
/// Dropping it stops the trace, without waiting for the background thread.
pub struct Trace {
    // Declared first, so it's dropped first: the thread can't exit while a callback is blocked.
    receiver: OwnedReceiver,
    thread: Thread,
}

impl Trace {
    /// Reads the `.etl` log file `file_name`.
    ///
    /// Opening it fails with `ERROR_INVALID_PARAMETER` if `file_name` is empty, contains a nul
    /// character, or is 1024 or more UTF-16 code units long.
    pub fn from_file(file_name: &str) -> TraceBuilder {
        TraceBuilder::new(Ok(file_name.into()), true)
    }

    /// Reads events from the running session `session_name` in real time. For a session you have a
    /// [`Session`](crate::controller::Session) for, use
    /// [`connect_realtime`](crate::controller::Session::connect_realtime) instead.
    ///
    /// If the session doesn't exist, or doesn't deliver events in real time, getting the first event
    /// fails with `ERROR_WMI_INSTANCE_NOT_FOUND`.
    ///
    /// Opening it fails with `ERROR_INVALID_PARAMETER` if `session_name` is empty, contains a nul
    /// character, or is 1024 or more UTF-16 code units long.
    pub fn from_session(session_name: &str) -> TraceBuilder {
        TraceBuilder::new(Ok(session_name.into()), false)
    }

    /// Blocks until the next event arrives, and returns it, or `None` once the trace has ended.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "Trace"))]
    #[allow(clippy::should_implement_trait)] // `Iterator` can't report errors with `?`
    pub fn next(&mut self) -> Result<Option<EventRecord<'static>>, crate::Error> {
        match self.receiver.receive(None) {
            Received::Event(evt) => Ok(Some(evt)),
            Received::Finished => self.thread.end_of_trace(),
            Received::Timeout => unreachable!("waited without a timeout"),
        }
    }

    /// Like [`next`](Self::next), but returns [`EventOrTimeout::Timeout`] if no event arrives within
    /// `timeout`, so a real-time session that receives no events can't block it.
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use etw_helpers::consumer::{EventOrTimeout, Trace};
    ///
    /// let mut trace = Trace::from_session("my-session").begin_processing()?;
    /// while let Some(evt) = trace.next_timeout(Duration::from_secs(1))? {
    ///     let EventOrTimeout::Event(evt) = evt else {
    ///         println!("no events in the last second");
    ///         continue;
    ///     };
    ///     println!("event {}", evt.id());
    /// }
    /// # Ok::<(), etw_helpers::Error>(())
    /// ```
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "Trace"))]
    pub fn next_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<EventOrTimeout<'static>>, crate::Error> {
        match self.receiver.receive(Some(timeout)) {
            Received::Event(evt) => Ok(Some(EventOrTimeout::Event(evt))),
            Received::Finished => self.thread.end_of_trace(),
            Received::Timeout => Ok(Some(EventOrTimeout::Timeout)),
        }
    }

    /// Async version of [`next`](Self::next), for any executor.
    ///
    /// Dropping the future before it completes doesn't lose an event, so it can be raced against
    /// other futures, or wrapped in your executor's timeout.
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "Trace", future = true)
    )]
    pub async fn next_async(&mut self) -> Result<Option<EventRecord<'static>>, crate::Error> {
        match self.receiver.receive_async().await {
            Some(evt) => Ok(Some(evt)),
            None => self.thread.end_of_trace(),
        }
    }

    /// Converts the trace into a [`futures_core::Stream`] of its events. With the `futures` feature.
    #[cfg(feature = "futures")]
    pub fn into_stream(self) -> TraceStream {
        TraceStream { trace: self }
    }

    /// Stops the trace without waiting for the background thread. Keep getting events until the trace
    /// ends: a real-time session still delivers the events ETW has already buffered. A log file's
    /// remaining events are discarded. Does nothing if the trace has already ended.
    pub fn stop(&mut self) {
        let receiver = &mut self.receiver;
        self.thread.stop(|| receiver.cancel());
    }

    // Waits up to `timeout` for ProcessTrace to return, and returns its result.
    #[cfg(test)]
    pub(crate) fn wait_finished(&self, timeout: Duration) -> Option<Result<(), crate::Error>> {
        self.thread.thread.wait_result(timeout)
    }

    /// Stops the trace, discarding any remaining events, and waits for the background thread to exit.
    ///
    /// Returns the error that ended the trace, if any, even if it has already been returned. Stopping
    /// the trace early isn't an error.
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        self.thread.stop_and_wait(self.receiver)
    }
}

/// Blocks until each event arrives.
impl IntoIterator for Trace {
    type Item = Result<EventRecord<'static>, crate::Error>;
    type IntoIter = TraceIntoIter;

    fn into_iter(self) -> TraceIntoIter {
        TraceIntoIter { trace: self }
    }
}

/// Blocks until each event arrives.
impl<'a> IntoIterator for &'a mut Trace {
    type Item = Result<EventRecord<'static>, crate::Error>;
    type IntoIter = TraceIter<'a>;

    fn into_iter(self) -> TraceIter<'a> {
        TraceIter { trace: self }
    }
}

/// An [`Iterator`] over the events of a [`Trace`], returned by its
/// [`into_iter`](IntoIterator::into_iter). Dropping it stops the trace.
///
/// If the trace fails, the last item is the error.
pub struct TraceIntoIter {
    trace: Trace,
}

impl Iterator for TraceIntoIter {
    type Item = Result<EventRecord<'static>, crate::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.trace.next().transpose()
    }
}

/// An [`Iterator`] over the events of a `&mut` [`Trace`], returned by its
/// [`into_iter`](IntoIterator::into_iter). The trace keeps running when it's dropped.
///
/// If the trace fails, the last item is the error.
pub struct TraceIter<'a> {
    trace: &'a mut Trace,
}

impl Iterator for TraceIter<'_> {
    type Item = Result<EventRecord<'static>, crate::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        self.trace.next().transpose()
    }
}

/// A [`Stream`](futures_core::Stream) of the events of a [`Trace`], returned by
/// [`Trace::into_stream`]. Dropping it stops the trace.
///
/// If the trace fails, the last item is the error.
#[cfg(feature = "futures")]
pub struct TraceStream {
    trace: Trace,
}

#[cfg(feature = "futures")]
impl futures_core::Stream for TraceStream {
    type Item = Result<EventRecord<'static>, crate::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.trace.receiver.poll_receive(cx).map(|evt| match evt {
            Some(evt) => Some(Ok(evt)),
            None => self.trace.thread.end_of_trace().transpose(),
        })
    }
}

/// Like [`Trace`], but lends each event straight from the ETW buffer instead of copying it. The
/// background thread waits until you move on to the next event. Opt in to it with
/// [`TraceBuilder::begin_processing_borrowed`].
///
/// Prefer [`Trace`] unless you need one of these:
///
/// - Less memory: no events are queued, which matters if they're large and handled slowly.
/// - Speed with large events (tens of kilobytes). For smaller ones, handing each event over between
///   threads costs more than copying it.
///
/// ```no_run
/// use etw_helpers::consumer::Trace;
///
/// let mut trace = Trace::from_file("sample.etl").begin_processing_borrowed()?;
/// while let Some(evt) = trace.next()? {
///     println!("event {}", evt.id());
/// }
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// Each event borrows the trace mutably until you move on, so this can't be an [`Iterator`]. Use
/// [`EventRecord::into_owned`] to keep an event.
pub struct BorrowedTrace {
    // Declared first, so it's dropped first: the thread can't exit while an event is lent.
    receiver: LentReceiver,
    thread: Thread,
}

impl BorrowedTrace {
    /// Blocks until the next event arrives, and returns it, or `None` once the trace has ended.
    ///
    /// Holding an event across the next call is a compile error:
    ///
    /// ```compile_fail,E0499
    /// # use etw_helpers::consumer::BorrowedTrace;
    /// # fn f(trace: &mut BorrowedTrace) {
    /// let first = trace.next();
    /// let second = trace.next(); // cannot borrow `*trace` as mutable more than once at a time
    /// drop(first);
    /// # }
    /// ```
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BorrowedTrace"))]
    #[allow(clippy::should_implement_trait)] // `Iterator` can't lend its items
    pub fn next(&mut self) -> Result<Option<EventRecord<'_>>, crate::Error> {
        match self.receiver.receive(None) {
            Received::Event(evt) => Ok(Some(evt)),
            Received::Finished => self.thread.end_of_trace(),
            Received::Timeout => unreachable!("waited without a timeout"),
        }
    }

    /// Like [`next`](Self::next), but returns [`EventOrTimeout::Timeout`] if no event arrives within
    /// `timeout`, so a real-time session that receives no events can't block it.
    ///
    /// ```compile_fail,E0499
    /// # use etw_helpers::consumer::BorrowedTrace;
    /// # fn f(trace: &mut BorrowedTrace, timeout: std::time::Duration) {
    /// let first = trace.next_timeout(timeout);
    /// let second = trace.next_timeout(timeout); // cannot borrow `*trace` as mutable more than once
    /// drop(first);
    /// # }
    /// ```
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "BorrowedTrace"))]
    pub fn next_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<EventOrTimeout<'_>>, crate::Error> {
        match self.receiver.receive(Some(timeout)) {
            Received::Event(evt) => Ok(Some(EventOrTimeout::Event(evt))),
            Received::Finished => self.thread.end_of_trace(),
            Received::Timeout => Ok(Some(EventOrTimeout::Timeout)),
        }
    }

    /// Async version of [`next`](Self::next), for any executor.
    ///
    /// Dropping the future before it completes doesn't lose an event, so it can be raced against
    /// other futures, or wrapped in your executor's timeout.
    ///
    /// ```compile_fail,E0499
    /// # use etw_helpers::consumer::BorrowedTrace;
    /// # async fn f(trace: &mut BorrowedTrace) {
    /// let first = trace.next_async().await;
    /// let second = trace.next_async().await; // cannot borrow `*trace` as mutable more than once
    /// drop(first);
    /// # }
    /// ```
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "BorrowedTrace", future = true)
    )]
    pub async fn next_async(&mut self) -> Result<Option<EventRecord<'_>>, crate::Error> {
        match self.receiver.receive_async().await {
            Some(evt) => Ok(Some(evt)),
            None => self.thread.end_of_trace(),
        }
    }

    /// Stops the trace without waiting for the background thread; see [`Trace::stop`].
    pub fn stop(&mut self) {
        let receiver = &mut self.receiver;
        self.thread.stop(|| receiver.cancel());
    }

    /// Stops the trace and waits for the background thread to exit; see [`Trace::stop_and_wait`].
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        self.thread.stop_and_wait(self.receiver)
    }
}

/// A log file or real-time session being processed on a background thread, which calls an
/// [`EventProcessor`] for each event. Started by [`TraceBuilder::begin_processing_with`].
///
/// ```no_run
/// use etw_helpers::consumer::{EventProcessor, EventRecord, Trace};
///
/// struct Print;
///
/// impl EventProcessor for Print {
///     fn on_event(&self, evt: EventRecord<'_>) -> Result<(), etw_helpers::Error> {
///         println!("event {}", evt.id());
///         Ok(())
///     }
/// }
///
/// // Waits until the whole file has been read.
/// Trace::from_file("sample.etl").begin_processing_with(Print)?.wait()?;
/// # Ok::<(), etw_helpers::Error>(())
/// ```
///
/// A trace ends when its log file has been read to the end, its session stops, you
/// [`stop`](Self::stop) it, or its processor returns an error.
///
/// Dropping it stops the trace, without waiting for the background thread. The processor isn't called
/// for any more events, though it may still be handling one.
#[must_use = "dropping it stops the trace"]
pub struct ProcessorTrace {
    thread: ProcessTraceThread,
}

impl ProcessorTrace {
    /// Stops the trace without waiting for the background thread. The processor is still called for
    /// the events that a real-time session has already buffered, but not for the rest of a log file.
    /// Does nothing if the trace has already ended.
    pub fn stop(&self) {
        self.thread.stop();
    }

    /// Waits for the trace to end, and for the processor to be dropped. A real-time session's trace
    /// only ends once something stops it.
    ///
    /// Returns the error that ended the trace, if any, including one from the processor. Stopping the
    /// trace isn't an error. Returns `E_UNEXPECTED` if [`EventProcessor::complete`] or dropping the
    /// processor panicked.
    pub fn wait(mut self) -> Result<(), crate::Error> {
        self.thread.wait()
    }

    /// Like [`wait`](Self::wait), but returns `None` if the trace is still running after `timeout`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<Result<(), crate::Error>> {
        self.thread.wait_timeout(timeout)
    }

    /// Stops the trace like [`stop`](Self::stop), and then waits for it to end like
    /// [`wait`](Self::wait).
    pub fn stop_and_wait(self) -> Result<(), crate::Error> {
        self.stop();
        self.wait()
    }
}
