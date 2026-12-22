// The ProcessTrace thread still uses `std`, so this module links it even when the rest of the
// crate is `no_std`.
extern crate std;

use alloc::sync::Arc;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;

use windows_sys::Win32::{
    Foundation::{ERROR_INVALID_HANDLE, ERROR_SUCCESS, GetLastError},
    System::Diagnostics::Etw::*,
};

use crate::consumer::lock::Lock;
use crate::name::{NAME_LEN, encode_name};

#[repr(C)]
struct EventTraceLogFile {
    props: EVENT_TRACE_LOGFILEW,
    name: [u16; NAME_LEN],
}

struct SharedThreadData {
    // When true, all callbacks from ProcessTrace will return immediately without calling into the processor
    stop_callbacks: AtomicBool,
    // The lifetime of this session handle will be at least as long as the call to ProcessTrace.
    // `INVALID_TRACE_HANDLE` once the trace has been closed.
    session_handle: AtomicU64,
    // ProcessTrace's result, once it has returned. Notified when it's set.
    result: Lock<Option<windows_sys::core::HRESULT>>,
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
    fn inner_callback(&self, event_record: &EVENT_RECORD) -> Result<(), crate::Error> {
        if self.shared_data.stop_callbacks.load(Ordering::Relaxed) {
            Ok(())
        } else {
            <C as EventProcessor>::on_event_raw(&self.processor, event_record)
        }
    }

    fn process_trace_complete(&self, err: crate::Error) {
        <C as EventProcessor>::complete(&self.processor, err);
    }
}

/// A wrapper around the Win32 OpenTrace function.
/// Opens an ETW session, either for an existing real-time session or
/// for a file. Does not start processing events until [`process_trace`](Self::process_trace) is called.
pub struct ProcessTraceHandle<C>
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
    /// Opens the running real-time session `session_name`, delivering its events to `processor`.
    ///
    /// Fails with `ERROR_INVALID_PARAMETER` if `session_name` is empty, contains a nul character, or
    /// is 1024 or more UTF-16 code units long.
    pub fn from_session(session_name: &str, processor: C) -> Result<Self, crate::Error> {
        Self::create(session_name, false, processor)
    }

    /// Opens the `.etl` log file `file_name`, delivering its events to `processor`.
    ///
    /// Fails with `ERROR_INVALID_PARAMETER` if `file_name` is empty, contains a nul character, or is
    /// 1024 or more UTF-16 code units long.
    pub fn from_file(file_name: &str, processor: C) -> Result<Self, crate::Error> {
        Self::create(file_name, true, processor)
    }

    fn create(name: &str, is_file: bool, processor: C) -> Result<Self, crate::Error> {
        if name.is_empty() {
            return Err(crate::Error::from_hresult(
                crate::error::E_INVALID_PARAMETER,
            ));
        }
        let name = encode_name(name)?;

        unsafe {
            let shared_data = Arc::new(SharedThreadData {
                stop_callbacks: AtomicBool::new(false),
                session_handle: AtomicU64::new(INVALID_TRACE_HANDLE), // Will be set below
                result: Lock::new(None),
                is_file,
            });

            let callback_data = Arc::new(CallbackThreadData {
                processor,
                shared_data: shared_data.clone(),
            });

            let mut log = {
                let mut props: EventTraceLogFile = core::mem::zeroed();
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
            core::ptr::with_exposed_provenance(logfile.Context as usize);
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
            core::ptr::with_exposed_provenance(evt.UserContext as usize);
        // A panic can't unwind into ETW: unwinding out of an `extern "system"` function aborts
        // the process.
        if !ctx.is_null() {
            let ctx = unsafe { &*ctx };
            let result = ctx.inner_callback(evt);
            if result.is_err() {
                ctx.shared_data.cancel_trace();
            }
        }
    }

    /// Starts a thread that runs ProcessTrace, calling the processor for each event on that thread.
    ///
    /// The returned [`ProcessTraceThread`] stops the trace when dropped. Fails if the thread can't be
    /// created.
    pub fn process_trace(mut self) -> Result<ProcessTraceThread, crate::Error> {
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

fn spawn_process_trace_thread<C>(
    callback_data: Arc<CallbackThreadData<C>>,
) -> Result<JoinHandle<Result<(), crate::Error>>, crate::Error>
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
            let mut err = unsafe {
                ProcessTrace(
                    handles.as_ptr(),
                    handles.len() as u32,
                    core::ptr::null(),
                    core::ptr::null(),
                )
            };
            // A real-time trace can be stopped before ProcessTrace has started, which then finds the
            // handle already closed. That isn't an error: stopping it later returns ERROR_SUCCESS.
            if err == ERROR_INVALID_HANDLE && shared_data.is_closed() {
                err = ERROR_SUCCESS;
            }

            // For log files, CloseTrace must be called only after ProcessTrace returns. For
            // real-time sessions this is idempotent and ensures the handle is closed even if the
            // session stopped externally.
            shared_data.close_trace();

            // Recorded before the processor is dropped, so it's available once a consumer sees
            // the trace end.
            let mut result = shared_data.result.lock();
            *result = Some(crate::Error::from_win32(err).code());
            result.unlock_and_notify_all();
            callback_data.process_trace_complete(crate::Error::from_win32(err));

            if err != ERROR_SUCCESS {
                Err(crate::Error::from_win32(err))
            } else {
                Ok(())
            }
        })
        .map_err(|err| match err.raw_os_error() {
            Some(code) => crate::Error::from_win32(code as u32),
            None => crate::Error::from_hresult(crate::error::E_UNEXPECTED),
        })
}

pub struct ProcessTraceThread {
    thread: Option<JoinHandle<Result<(), crate::Error>>>,
    inner: Arc<SharedThreadData>,
}

impl ProcessTraceThread {
    // Stops the trace without waiting for the thread; see `SharedThreadData::stop_trace`.
    pub(crate) fn stop(&self) {
        self.inner.stop_trace();
    }

    pub(crate) fn is_file(&self) -> bool {
        self.inner.is_file
    }

    // Closes the trace, and stops calling the processor for events still being delivered.
    pub(crate) fn cancel(&self) {
        self.inner.cancel_trace();
    }

    // ProcessTrace's result, once it has returned.
    pub(crate) fn result(&self) -> Option<windows_sys::core::HRESULT> {
        *self.inner.result.lock()
    }

    // Waits up to `timeout` for ProcessTrace to return, and returns its result.
    #[cfg(test)]
    pub(crate) fn wait_result(
        &self,
        timeout: core::time::Duration,
    ) -> Option<windows_sys::core::HRESULT> {
        let mut result = self.inner.result.lock();
        result.wait_while(Some(timeout), |r| r.is_none());
        *result
    }

    /// Stops the trace and blocks until the ProcessTrace thread exits.
    ///
    /// A log file's remaining events aren't delivered. For a real-time session, the events ETW has
    /// already handed to the consumer are still delivered to the processor before the thread
    /// exits, so a processor must not block
    /// indefinitely on them (for example, it should fail once whatever it hands events to is gone).
    /// The thread cannot exit while the processor's callback is blocked, so release or drop any
    /// event waiter first. ProcessTrace's own result is discarded; use
    /// [`stop_and_get_thread`](Self::stop_and_get_thread) to observe it.
    ///
    /// Returns `E_UNEXPECTED` if the trace was already stopped or the thread panicked.
    pub fn stop_and_wait(&mut self) -> Result<(), crate::Error> {
        match self.stop_and_get_thread() {
            Ok(t) => match t.join() {
                Ok(_) => Ok(()),
                Err(_) => Err(crate::Error::from_hresult(crate::error::E_UNEXPECTED)),
            },
            Err(e) => Err(e),
        }
    }

    /// Stops the trace without waiting and returns the ProcessTrace thread, whose result is
    /// ProcessTrace's result. A log file's remaining events aren't delivered. For real-time
    /// sessions, the events ETW has already handed to the consumer are still delivered to the
    /// processor before the thread exits.
    ///
    /// Returns `E_UNEXPECTED` if the trace was already stopped.
    pub fn stop_and_get_thread(
        &mut self,
    ) -> Result<JoinHandle<Result<(), crate::Error>>, crate::Error> {
        if let Some(t) = self.thread.take() {
            self.inner.stop_trace();
            Ok(t)
        } else {
            Err(crate::Error::from_hresult(crate::error::E_UNEXPECTED))
        }
    }
}

/// Dropping it closes the trace without waiting, and stops delivering events to the processor.
impl Drop for ProcessTraceThread {
    fn drop(&mut self) {
        if let Some(_t) = self.thread.take() {
            self.inner.cancel_trace();
        }
    }
}

/// Handles the events that ProcessTrace delivers, on the ProcessTrace thread.
///
/// Pass one to [`ProcessTraceHandle::from_session`] or [`ProcessTraceHandle::from_file`] to
/// handle raw `EVENT_RECORD`s directly on the ProcessTrace thread. For the event consumers in
/// this crate, use [`EventConsumer::from_file`](crate::consumer::EventConsumer::from_file) or
/// [`from_session`](crate::consumer::EventConsumer::from_session) instead, which connect them for you.
pub trait EventProcessor: Send + Sync {
    /// Called on the ProcessTrace thread for each event.
    ///
    /// `evt` is only valid for the duration of the call. An implementation that hands it to
    /// another thread must block until that thread has released it.
    ///
    /// Returning an error stops the trace. Don't panic: ETW calls this from C, which a panic can't
    /// unwind through, so a panic aborts the process. Use [`std::panic::catch_unwind`] around code
    /// that might.
    fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error>;

    /// Called once on the ProcessTrace thread after ProcessTrace returns, with its result.
    /// No more events will be delivered. The default does nothing.
    fn complete(&self, _err: crate::Error) {}
}

#[cfg(test)]
#[allow(non_upper_case_globals)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use crate::controller::{FileMode, SessionBuilder};

    use super::*;

    struct CountingConsumer {
        provider_id: windows_sys::core::GUID,
        count: Arc<AtomicUsize>,
        done: std::sync::mpsc::SyncSender<()>,
    }

    impl EventProcessor for CountingConsumer {
        fn on_event_raw(&self, evt: &EVENT_RECORD) -> Result<(), crate::Error> {
            if crate::test_util::guid_eq(&evt.EventHeader.ProviderId, &self.provider_id) {
                self.count.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }

        fn complete(&self, _err: crate::Error) {
            let _ = self.done.try_send(());
        }
    }

    #[test]
    fn from_file() -> Result<(), crate::Error> {
        const test_name: &str = "EtwConsumer-Rust-Tests-FromFile";
        let file_name = &crate::test_util::etl_path("ff.etl");

        let provider = Box::pin(tracelogging_dynamic::Provider::new(
            "from_file_test",
            &tracelogging_dynamic::Provider::options(),
        ));
        unsafe {
            provider.as_ref().register();
        }
        let provider_id = windows_sys::core::GUID::from_u128(provider.id().to_u128());

        {
            let h = SessionBuilder::new_file_mode(test_name, file_name, FileMode::Sequential)
                .start(true)?;
            h.enable_provider(&provider_id, 0xFF)?;

            let deadline = Instant::now() + Duration::from_secs(10);
            while !provider.enabled(tracelogging::Level::LogAlways, 0) {
                assert!(Instant::now() < deadline, "provider was never enabled");
                std::thread::sleep(Duration::from_millis(10));
            }

            let mut eb = tracelogging_dynamic::EventBuilder::new();
            eb.reset("test event", tracelogging::Level::LogAlways, 1, 0);
            for _ in 0..3 {
                assert_eq!(eb.write(&provider, None, None), 0);
            }
        } // Dropping the handle stops the session, flushing and closing the file

        let count = Arc::new(AtomicUsize::new(0));
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        let trace = ProcessTraceHandle::from_file(
            file_name,
            CountingConsumer {
                provider_id,
                count: count.clone(),
                done: done_tx,
            },
        )?;
        let mut thread = trace.process_trace()?;

        // ProcessTrace returns on its own at the end of the file
        assert!(
            done_rx.recv_timeout(Duration::from_secs(10)).is_ok(),
            "ProcessTrace did not finish"
        );
        let _ = thread.stop_and_wait();

        assert_eq!(count.load(Ordering::Relaxed), 3);

        Ok(())
    }
}
