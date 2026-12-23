use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::Duration;

use windows_sys::Win32::{
    Foundation::{ERROR_CANCELLED, ERROR_INVALID_HANDLE, ERROR_SUCCESS, GetLastError},
    System::Diagnostics::Etw::*,
};

use crate::consumer::event_record::EventRecord;
use crate::consumer::lock::Lock;
use crate::name::{NAME_LEN, encode_name};

#[repr(C)]
struct EventTraceLogFile {
    props: EVENT_TRACE_LOGFILEW,
    name: [u16; NAME_LEN],
}

struct ThreadState {
    // How the trace ended, once ProcessTrace has returned.
    result: Option<Result<(), crate::Error>>,
    // The thread has dropped the processor, and has nothing left to do.
    exiting: bool,
}

struct SharedThreadData {
    // When true, all callbacks from ProcessTrace will return immediately without calling into the processor
    stop_callbacks: AtomicBool,
    // Set when the caller stops or drops the trace, after which being cancelled isn't an error.
    stop_requested: AtomicBool,
    // The error that made the processor stop the trace, unless the caller had already stopped it.
    processor_error: OnceLock<crate::Error>,
    // The lifetime of this session handle will be at least as long as the call to ProcessTrace.
    // `INVALID_TRACE_HANDLE` once the trace has been closed.
    session_handle: AtomicU64,
    // Notified when it changes.
    state: Lock<ThreadState>,
    // Reading a log file rather than a real-time session.
    is_file: bool,
}

// `INVALID_PROCESSTRACE_HANDLE` is `(UINT64)UINTPTR_MAX`: `u64::MAX` on 64-bit Windows and
// `u32::MAX as u64` on 32-bit Windows. Also used as the sentinel once a handle has been closed.
const INVALID_TRACE_HANDLE: u64 = usize::MAX as u64;

impl SharedThreadData {
    // Closing a real-time trace isn't synchronous: events still in the buffers are delivered
    // before ProcessTrace returns. Join the ProcessTrace thread to wait for that. Closes the
    // handle only once, however often it's called.
    fn close_trace(&self) {
        let handle = self
            .session_handle
            .swap(INVALID_TRACE_HANDLE, Ordering::AcqRel);
        if handle != INVALID_TRACE_HANDLE {
            let _ = unsafe { CloseTrace(PROCESSTRACE_HANDLE { Value: handle }) };
        }
    }

    // Whether the trace has been closed (or was never opened).
    fn is_closed(&self) -> bool {
        self.session_handle.load(Ordering::Acquire) == INVALID_TRACE_HANDLE
    }

    // Stops delivering events to the processor. For real-time sessions, also closes the trace so
    // ProcessTrace returns promptly; for log files, `BufferCallback` returns FALSE to cancel
    // ProcessTrace, and `CloseTrace` is called only after ProcessTrace returns.
    fn cancel_trace(&self) {
        self.stop_callbacks.store(true, Ordering::Release);
        if !self.is_file {
            self.close_trace();
        }
    }

    // Stops the trace when asked to. A real-time trace is only closed, so the events ETW already
    // handed over are still delivered. For a log file, cancels via `BufferCallback` instead.
    fn stop_trace(&self) {
        self.stop_requested.store(true, Ordering::Release);
        if self.is_file {
            self.cancel_trace();
        } else {
            self.close_trace();
        }
    }
}

struct CallbackThreadData<C>
where
    C: EventProcessor + 'static,
{
    processor: C,
    shared_data: Arc<SharedThreadData>,
}

impl<C> CallbackThreadData<C>
where
    C: EventProcessor + 'static,
{
    // Per-event time on the ETW thread, including how long the processor holds the event.
    #[cfg_attr(
        feature = "hotpath",
        hotpath::measure(impl_type = "CallbackThreadData")
    )]
    fn inner_callback(&self, evt: EventRecord<'_>) -> Result<(), crate::Error> {
        if self.shared_data.stop_callbacks.load(Ordering::Relaxed) {
            Ok(())
        } else {
            self.processor.on_event(evt)
        }
    }

    fn process_trace_complete(&self, result: Result<(), crate::Error>) {
        self.processor.complete(result);
    }
}

/// A trace opened with OpenTrace. Does not start processing events until
/// [`process_trace`](Self::process_trace) is called.
pub(crate) struct ProcessTraceHandle<C>
where
    C: EventProcessor + 'static,
{
    // Moved to the ProcessTrace thread by `process_trace`. Stored in an `Arc` (rather than a
    // `Box`) so moving it does not assert unique access and invalidate the pointer exposed to
    // ETW's callbacks. While it's still here, dropping the handle closes the trace.
    callback_data: Option<Arc<CallbackThreadData<C>>>,
    // Shared between the callback thread and the owning handle
    shared_data: Arc<SharedThreadData>,
}

impl<C> ProcessTraceHandle<C>
where
    C: EventProcessor + 'static,
{
    /// Opens the `.etl` log file `name`, or else the running real-time session `name`, delivering its
    /// events to `processor`.
    pub(crate) fn open(name: &str, is_file: bool, processor: C) -> Result<Self, crate::Error> {
        if name.is_empty() {
            return Err(crate::Error::from_hresult(
                crate::error::E_INVALID_PARAMETER,
            ));
        }
        let name = encode_name(name)?;

        unsafe {
            let shared_data = Arc::new(SharedThreadData {
                stop_callbacks: AtomicBool::new(false),
                stop_requested: AtomicBool::new(false),
                processor_error: OnceLock::new(),
                session_handle: AtomicU64::new(INVALID_TRACE_HANDLE), // Will be set below
                state: Lock::new(ThreadState {
                    result: None,
                    exiting: false,
                }),
                is_file,
            });

            let callback_data = Arc::new(CallbackThreadData {
                processor,
                shared_data: shared_data.clone(),
            });

            let mut log = {
                let mut props: EventTraceLogFile = std::mem::zeroed();
                props.props.Anonymous1.ProcessTraceMode = if is_file {
                    PROCESS_TRACE_MODE_EVENT_RECORD
                } else {
                    PROCESS_TRACE_MODE_EVENT_RECORD | PROCESS_TRACE_MODE_REAL_TIME
                };
                props.props.BufferCallback = Some(Self::buffer_callback);
                props.props.Anonymous2.EventRecordCallback = Some(Self::event_record_callback);

                props.name = name;

                // Cast through usize so tools can (potentially, in the future) track and understand
                // that the pointer we get back in the callback matches the exposed provenance.
                props.props.Context =
                    Arc::as_ptr(&callback_data).expose_provenance() as *const c_void as *mut c_void;

                props
            };

            // Only now that `log` is in its final location do pointers into it stay valid.
            if is_file {
                log.props.LogFileName = log.name.as_mut_ptr();
            } else {
                log.props.LoggerName = log.name.as_mut_ptr();
            }

            let hndl = OpenTraceW(&mut log.props);
            if hndl.Value == INVALID_TRACE_HANDLE {
                // Read before `callback_data` and `shared_data` are dropped.
                Err(crate::Error::from_win32(GetLastError()))
            } else {
                // Ordering::Relaxed, because we haven't spawned any threads yet
                shared_data
                    .session_handle
                    .store(hndl.Value, Ordering::Relaxed);
                Ok(ProcessTraceHandle {
                    callback_data: Some(callback_data),
                    shared_data,
                })
            }
        }
    }

    // Returning FALSE (0) stops ProcessTrace cleanly with ERROR_CANCELLED after the current
    // buffer, which is how log file traces are cancelled without calling CloseTrace prematurely.
    unsafe extern "system" fn buffer_callback(logfile: *mut EVENT_TRACE_LOGFILEW) -> u32 {
        let logfile = unsafe { &*logfile };
        let ctx: *const CallbackThreadData<C> =
            std::ptr::with_exposed_provenance(logfile.Context as usize);
        if ctx.is_null() {
            return 1;
        }
        let ctx = unsafe { &*ctx };
        u32::from(!ctx.shared_data.stop_callbacks.load(Ordering::Relaxed))
    }

    // This function is a member of ProcessTraceHandle because it needs to know type `C`
    unsafe extern "system" fn event_record_callback(event_record: *mut EVENT_RECORD) {
        // ETW guarantees the record is valid for the duration of the callback.
        let evt = unsafe { &*event_record };
        let ctx: *const CallbackThreadData<C> =
            std::ptr::with_exposed_provenance(evt.UserContext as usize);
        // A panic can't unwind into ETW: unwinding out of an `extern "system"` function aborts
        // the process.
        if !ctx.is_null() {
            let ctx = unsafe { &*ctx };
            // SAFETY: ETW guarantees that the record's buffers are valid and unmodified until this
            // callback returns, and `on_event` can't keep the event for longer.
            let result = ctx.inner_callback(unsafe { EventRecord::from_ref(evt) });
            if let Err(err) = result {
                if !ctx.shared_data.stop_requested.load(Ordering::Acquire) {
                    let _ = ctx.shared_data.processor_error.set(err);
                }
                ctx.shared_data.cancel_trace();
            }
        }
    }

    /// Starts a thread that runs ProcessTrace, calling the processor for each event on that thread.
    ///
    /// The returned [`ProcessTraceThread`] stops the trace when dropped. Fails if the thread can't be
    /// created.
    pub(crate) fn process_trace(mut self) -> Result<ProcessTraceThread, crate::Error> {
        let Some(callback_data) = self.callback_data.take() else {
            return Err(crate::Error::from_hresult(crate::error::E_UNEXPECTED));
        };
        let thread = spawn_process_trace_thread(callback_data).inspect_err(|_| {
            // Neither the thread nor `Drop` will close the trace, now that `callback_data` is gone.
            self.shared_data.close_trace();
        })?;

        Ok(ProcessTraceThread {
            thread: Some(thread),
            inner: self.shared_data.clone(),
        })
    }
}

/// Dropping a handle that was never passed to [`process_trace`](ProcessTraceHandle::process_trace)
/// closes the trace.
impl<C> Drop for ProcessTraceHandle<C>
where
    C: EventProcessor + 'static,
{
    fn drop(&mut self) {
        if self.callback_data.is_some() {
            self.shared_data.close_trace();
        }
    }
}

struct SignalExiting<'a>(&'a SharedThreadData);

impl Drop for SignalExiting<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock();
        state.exiting = true;
        state.unlock_and_notify_all();
    }
}

fn spawn_process_trace_thread<C>(
    callback_data: Arc<CallbackThreadData<C>>,
) -> Result<JoinHandle<()>, crate::Error>
where
    C: EventProcessor + 'static,
{
    // The callbacks keep using `callback_data.shared_data`, so the thread takes its own reference.
    let shared_data = callback_data.shared_data.clone();
    let handles = [PROCESSTRACE_HANDLE {
        Value: shared_data.session_handle.load(Ordering::Acquire),
    }];
    std::thread::Builder::new()
        .spawn(move || {
            // Dropped in reverse order: the thread only signals that it's exiting once the processor
            // is gone, even if the processor panics.
            let _signal = SignalExiting(&shared_data);
            let callback_data = callback_data;

            let err = unsafe {
                ProcessTrace(
                    handles.as_ptr(),
                    handles.len() as u32,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            let result = match (shared_data.processor_error.get(), err) {
                (Some(err), _) => Err(*err),
                (None, ERROR_SUCCESS) => Ok(()),
                // Stopping a log file early cancels ProcessTrace.
                (None, ERROR_CANCELLED) if shared_data.stop_requested.load(Ordering::Acquire) => {
                    Ok(())
                }
                // A real-time trace can be stopped before ProcessTrace has started, which then finds
                // the handle already closed. Stopping it later returns ERROR_SUCCESS.
                (None, ERROR_INVALID_HANDLE) if shared_data.is_closed() => Ok(()),
                (None, err) => Err(crate::Error::from_win32(err)),
            };

            // For log files, CloseTrace must be called only after ProcessTrace returns. For
            // real-time sessions this is idempotent and ensures the handle is closed even if the
            // session stopped externally.
            shared_data.close_trace();

            // Recorded before the processor is dropped, so it's available once a consumer sees
            // the trace end.
            let mut state = shared_data.state.lock();
            state.result = Some(result);
            state.unlock_and_notify_all();
            callback_data.process_trace_complete(result);
        })
        .map_err(|err| match err.raw_os_error() {
            Some(code) => crate::Error::from_win32(code as u32),
            None => crate::Error::from_hresult(crate::error::E_UNEXPECTED),
        })
}

/// The background thread running ProcessTrace.
///
/// Dropping it closes the trace without waiting, and stops delivering events to the processor.
pub(crate) struct ProcessTraceThread {
    // `None` once it has been joined.
    thread: Option<JoinHandle<()>>,
    inner: Arc<SharedThreadData>,
}

impl ProcessTraceThread {
    /// Stops the trace without waiting for the thread; see `SharedThreadData::stop_trace`.
    pub(crate) fn stop(&self) {
        self.inner.stop_trace();
    }

    pub(crate) fn is_file(&self) -> bool {
        self.inner.is_file
    }

    /// How the trace ended, once ProcessTrace has returned.
    pub(crate) fn result(&self) -> Option<Result<(), crate::Error>> {
        self.inner.state.lock().result
    }

    /// Waits up to `timeout` for ProcessTrace to return, but not for the thread to exit.
    #[cfg(test)]
    pub(crate) fn wait_result(&self, timeout: Duration) -> Option<Result<(), crate::Error>> {
        let mut state = self.inner.state.lock();
        state.wait_while(Some(timeout), |s| s.result.is_none());
        state.result
    }

    /// Waits for the thread to exit, which it only does once the trace has ended and the processor has
    /// been dropped. Returns the error that ended the trace, or `E_UNEXPECTED` if the processor
    /// panicked.
    pub(crate) fn wait(&mut self) -> Result<(), crate::Error> {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            self.inner.state.lock().result = Some(Err(unexpected()));
        }
        self.result().unwrap_or(Err(unexpected()))
    }

    /// Like `wait`, but returns `None` if the thread doesn't exit within `timeout`.
    pub(crate) fn wait_timeout(&mut self, timeout: Duration) -> Option<Result<(), crate::Error>> {
        let mut state = self.inner.state.lock();
        state.wait_while(Some(timeout), |s| !s.exiting);
        let exiting = state.exiting;
        drop(state);
        exiting.then(|| self.wait())
    }
}

impl Drop for ProcessTraceThread {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.inner.stop_requested.store(true, Ordering::Release);
            self.inner.cancel_trace();
        }
    }
}

fn unexpected() -> crate::Error {
    crate::Error::from_hresult(crate::error::E_UNEXPECTED)
}

/// Handles the events that ProcessTrace delivers, on the ProcessTrace thread.
///
/// Pass one to [`TraceBuilder::begin_processing_with`](crate::consumer::TraceBuilder::begin_processing_with) to handle
/// events directly on the ProcessTrace thread. To read them from your own thread, use
/// [`Trace`](crate::consumer::Trace) instead.
pub trait EventProcessor: Send + Sync {
    /// Called on the ProcessTrace thread for each event.
    ///
    /// `evt` borrows ETW's buffers, so use [`EventRecord::into_owned`] to keep it.
    ///
    /// Returning an error stops the trace, which then ends with that error. Don't panic: ETW calls
    /// this from C, which a panic can't unwind through, so a panic aborts the process. Use
    /// [`std::panic::catch_unwind`] around code that might.
    fn on_event(&self, evt: EventRecord<'_>) -> Result<(), crate::Error>;

    /// Called once on the ProcessTrace thread after ProcessTrace returns, with the error that ended
    /// the trace, if any. No more events will be delivered. The default does nothing.
    fn complete(&self, _result: Result<(), crate::Error>) {}
}
