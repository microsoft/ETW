use std::borrow::Cow;

use windows_sys::Win32::{
    Foundation::{ERROR_NOT_SUPPORTED, ERROR_SUCCESS, ERROR_WMI_INSTANCE_NOT_FOUND},
    System::Diagnostics::Etw::*,
};
use windows_sys::core::GUID;

use crate::consumer::TraceBuilder;
use crate::name::{NAME_LEN, encode_name};

#[repr(C)]
struct EventTraceProperties {
    props: EVENT_TRACE_PROPERTIES,
    session_name: [u16; NAME_LEN],
    file_name: [u16; NAME_LEN],
}

impl EventTraceProperties {
    fn statistics(&self) -> SessionStatistics {
        SessionStatistics {
            events_lost: self.props.EventsLost,
            buffers_written: self.props.BuffersWritten,
            log_buffers_lost: self.props.LogBuffersLost,
            real_time_buffers_lost: self.props.RealTimeBuffersLost,
        }
    }

    // Byte offsets of the inline name buffers, as ETW expects in LoggerNameOffset/LogFileNameOffset
    const SESSION_NAME_OFFSET: u32 =
        std::mem::offset_of!(EventTraceProperties, session_name) as u32;
    const FILE_NAME_OFFSET: u32 = std::mem::offset_of!(EventTraceProperties, file_name) as u32;

    fn empty_for_query() -> EventTraceProperties {
        unsafe {
            let mut props: EventTraceProperties = std::mem::zeroed();
            props.props.Wnode.BufferSize = std::mem::size_of::<Self>() as u32;
            props.props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;

            props.props.LoggerNameOffset = Self::SESSION_NAME_OFFSET;
            props.props.LogFileNameOffset = Self::FILE_NAME_OFFSET;

            props
        }
    }
}

/// A running ETW session, which collects events from the providers enabled in it.
///
/// Dropping one returned by [`EtwSessionBuilder::start`] **stops the session**, ignoring any error;
/// call [`detach`](Self::detach) to leave it running, or [`stop`](Self::stop) to find out whether it
/// stopped. Dropping one returned by [`attach`](Self::attach) leaves the session running.
///
/// To read its events as they arrive, use [`connect_realtime`](Self::connect_realtime).
///
/// Something else can stop the session at any time. After that, everything fails with
/// `ERROR_WMI_INSTANCE_NOT_FOUND`, even if another session with the same name has started since.
pub struct Session {
    // ETW reuses handles as soon as a session stops, which something else can do at any time. So a
    // handle alone could refer to an unrelated session.
    handle: CONTROLTRACE_HANDLE,
    // ETW rejects a handle that doesn't match the name passed with it.
    name: Box<[u16; NAME_LEN]>,
    // Unique to each session, unlike the name and handle of one that has been restarted.
    id: GUID,
    stop_on_drop: bool,
}

// Queries or stops the session that has this handle and name, or only this name if the handle is 0.
fn control_trace(
    handle: CONTROLTRACE_HANDLE,
    name: &[u16; NAME_LEN],
    code: EVENT_TRACE_CONTROL,
) -> Result<EventTraceProperties, crate::Error> {
    let mut properties = EventTraceProperties::empty_for_query();
    // SAFETY: `name` is nul-terminated, and `properties` holds its own size and name offsets.
    let err = unsafe { ControlTraceW(handle, name.as_ptr(), (&raw mut properties).cast(), code) };
    if err != ERROR_SUCCESS {
        return Err(crate::Error::from_win32(err));
    }
    Ok(properties)
}

// windows-sys GUIDs don't implement `PartialEq`.
fn guid_bytes(guid: &GUID) -> (u32, u16, u16, [u8; 8]) {
    (guid.data1, guid.data2, guid.data3, guid.data4)
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.stop_on_drop {
            let _ = self.stop_session();
        }
    }
}

/// Counts of a session's buffers and lost events, since it started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionStatistics {
    /// Events that weren't recorded, because no buffer had room for them. If there are any, use more
    /// or larger buffers; see [`EtwSessionBuilder::buffer_counts`].
    pub events_lost: u32,
    /// Buffers written to the log file or delivered in real time.
    pub buffers_written: u32,
    /// Buffers that couldn't be written to the log file.
    pub log_buffers_lost: u32,
    /// Buffers that couldn't be delivered in real time, usually because the consumer is too slow.
    pub real_time_buffers_lost: u32,
}

/// How a session writes its log file.
#[non_exhaustive]
pub enum FileMode {
    /// Writes to one file, with no maximum size.
    Sequential,
    /// Overwrites the oldest events once the file reaches `maximum_file_size_in_kilobytes`.
    Circular { maximum_file_size_in_kilobytes: u32 },
    //Append, // Nobody should or does use this, so we're not going to implement it
    /// Starts a new file each time the current one reaches `maximum_file_size_in_kilobytes`.
    /// The file name must contain a `%d` format specifier.
    NewFile { maximum_file_size_in_kilobytes: u32 },
}

enum LogFileMode {
    File(FileMode),
    Buffering,
    RealTime,
}

/// Configures and starts a session. Created by [`SessionBuilder`].
#[must_use = "a session doesn't run until it's started"]
pub struct EtwSessionBuilder<FM> {
    //props: EventTraceProperties,
    session_name: Cow<'static, str>,
    file_name: Cow<'static, str>,
    buffer_size: u16,
    min_buffers: u16,
    max_buffers: u16,
    _maximum_file_size_in_kilobytes: u32,
    log_file_mode: LogFileMode,
    nonpaged: bool,
    _system_logger: bool,
    realtime: bool,
    replace_existing: bool,
    _p: std::marker::PhantomData<FM>,
}

#[doc(hidden)]
pub trait SessionMode {}
#[doc(hidden)]
pub struct FileModeSession {}
impl SessionMode for FileModeSession {}
#[doc(hidden)]
pub struct BufferingModeSession {}
impl SessionMode for BufferingModeSession {}
#[doc(hidden)]
pub struct RealtimeModeSession {}
impl SessionMode for RealtimeModeSession {}

// Options only available to file mode sessions
impl EtwSessionBuilder<FileModeSession> {
    /// Also delivers events to real-time consumers (see
    /// [`Session::connect_realtime`]) in addition to writing them to the log file.
    pub fn realtime_event_delivery(mut self) -> Self {
        self.realtime = true;
        self
    }
}

// Options only available to buffering mode sessions
impl EtwSessionBuilder<BufferingModeSession> {}

/// Creates builders for each kind of session.
pub struct SessionBuilder {}

impl SessionBuilder {
    /// Creates a builder for a buffering-mode session, which keeps events in
    /// in-memory buffers only and does not write a log file.
    pub fn new_buffering_mode(session_name: &str) -> EtwSessionBuilder<BufferingModeSession> {
        let mut builder = EtwSessionBuilder::create(session_name);
        builder.log_file_mode = LogFileMode::Buffering;

        builder
    }

    /// Creates a builder for a session that only delivers events to real-time consumers (see
    /// [`Session::connect_realtime`]), and does not write a log file.
    pub fn new_realtime_mode(session_name: &str) -> EtwSessionBuilder<RealtimeModeSession> {
        let mut builder = EtwSessionBuilder::create(session_name);
        builder.log_file_mode = LogFileMode::RealTime;

        builder
    }

    /// Creates a builder for a session that logs events to `file_name` using `file_mode`.
    pub fn new_file_mode(
        session_name: &str,
        file_name: &str,
        file_mode: FileMode,
    ) -> EtwSessionBuilder<FileModeSession> {
        let mut builder = EtwSessionBuilder::create(session_name);
        builder.file_name = Cow::Owned(file_name.to_string());
        builder.log_file_mode = LogFileMode::File(file_mode);

        builder
    }
}

impl<FM> EtwSessionBuilder<FM>
where
    FM: SessionMode,
{
    #[doc(hidden)]
    fn create(session_name: &str) -> Self {
        EtwSessionBuilder::<FM> {
            session_name: Cow::Owned(session_name.to_string()),
            file_name: Cow::Borrowed(""),
            buffer_size: 64,
            min_buffers: 2,
            max_buffers: 2,
            _maximum_file_size_in_kilobytes: 0,
            log_file_mode: LogFileMode::Buffering,
            nonpaged: false,
            _system_logger: false,
            realtime: false,
            replace_existing: false,
            _p: std::marker::PhantomData,
        }
    }

    /// Sets the size of each session buffer in kilobytes. Defaults to 64.
    pub fn buffer_size_kb(mut self, buffer_size_in_kilobytes: u16) -> Self {
        self.buffer_size = buffer_size_in_kilobytes;
        self
    }

    /// Sets the minimum and maximum number of session buffers. Each defaults to 2.
    ///
    /// ETW allocates the minimum number of buffers when the session starts, and adds more, up to
    /// the maximum, as needed.
    pub fn buffer_counts(mut self, minimum_buffer_count: u16, maximum_buffer_count: u16) -> Self {
        self.min_buffers = minimum_buffer_count;
        self.max_buffers = maximum_buffer_count;
        self
    }

    /// Allocates session buffers from the nonpaged pool instead of the default paged pool.
    ///
    /// Required for sessions that receive events from kernel-mode providers, which
    /// cannot log to paged-memory sessions.
    pub fn nonpaged_pool(mut self) -> Self {
        self.nonpaged = true;
        self
    }

    /// Stops any running session with the same name before starting. Without this, starting fails if
    /// the name is already in use.
    pub fn replace_existing(mut self) -> Self {
        self.replace_existing = true;
        self
    }

    /// Starts the session.
    ///
    /// Fails with `ERROR_INVALID_PARAMETER` if the session or file name contains a nul character or
    /// is 1024 or more UTF-16 code units long.
    ///
    /// The returned handle **stops the session when dropped**; call
    /// [`Session::detach`] to leave it running.
    #[cfg_attr(feature = "hotpath", hotpath::measure(impl_type = "EtwSessionBuilder"))]
    pub fn start(self) -> Result<Session, crate::Error> {
        // TODO: Validate

        let mut max_file_size = 0;

        let mut session_handle = CONTROLTRACE_HANDLE { Value: 0 };
        let mut properties = EventTraceProperties::empty_for_query();
        properties.session_name = encode_name(&self.session_name)?;

        let mut log_file_mode;

        if let LogFileMode::File(file_mode) = &self.log_file_mode {
            match *file_mode {
                FileMode::Circular {
                    maximum_file_size_in_kilobytes: kb,
                } => {
                    max_file_size = kb;
                    log_file_mode = EVENT_TRACE_FILE_MODE_CIRCULAR;
                }
                FileMode::Sequential => {
                    log_file_mode = EVENT_TRACE_FILE_MODE_SEQUENTIAL;
                }
                FileMode::NewFile {
                    maximum_file_size_in_kilobytes: kb,
                } => {
                    max_file_size = kb;
                    log_file_mode = EVENT_TRACE_FILE_MODE_NEWFILE;
                }
            }

            // MaximumFileSize is in megabytes unless this flag is set.
            if max_file_size != 0 {
                log_file_mode |= EVENT_TRACE_USE_KBYTES_FOR_SIZE;
            }

            properties.file_name = encode_name(&self.file_name)?;

            if self.realtime {
                log_file_mode |= EVENT_TRACE_REAL_TIME_MODE;
            }
        } else {
            log_file_mode = match self.log_file_mode {
                LogFileMode::RealTime => EVENT_TRACE_REAL_TIME_MODE,
                _ => EVENT_TRACE_BUFFERING_MODE,
            };
            properties.props.LogFileNameOffset = 0;
        }

        if !self.nonpaged {
            log_file_mode |= EVENT_TRACE_USE_PAGED_MEMORY;
        }

        properties.props = EVENT_TRACE_PROPERTIES {
            Wnode: WNODE_HEADER {
                ClientContext: 1,

                ..properties.props.Wnode
            },
            BufferSize: self.buffer_size as u32,
            MinimumBuffers: self.min_buffers as u32,
            MaximumBuffers: self.max_buffers as u32,
            LogFileMode: log_file_mode,
            FlushTimer: 1,
            MaximumFileSize: max_file_size,

            ..properties.props
        };

        unsafe {
            if self.replace_existing {
                // Ignore errors, so StartTrace reports them.
                let _ = Session::attach_encoded(properties.session_name).and_then(Session::stop);
            }

            let ptr = (&raw mut properties).cast();
            let err = StartTraceW(&mut session_handle, properties.session_name.as_ptr(), ptr);

            if err != ERROR_SUCCESS {
                Err(crate::Error::from_win32(err))
            } else {
                Ok(Session {
                    handle: session_handle,
                    name: Box::new(properties.session_name),
                    id: properties.props.Wnode.Guid,
                    stop_on_drop: true,
                })
            }
        }
    }
}

impl Session {
    /// Attaches to an already-running ETW session by name.
    ///
    /// Dropping the returned `Session` leaves the session running, since you didn't start it. Call
    /// [`stop`](Self::stop) to stop it.
    ///
    /// Fails with `ERROR_INVALID_PARAMETER` if `session_name` is empty, contains a nul character, or
    /// is 1024 or more UTF-16 code units long.
    pub fn attach(session_name: &str) -> Result<Session, crate::Error> {
        Self::attach_encoded(encode_name(session_name)?)
    }

    fn attach_encoded(name: [u16; NAME_LEN]) -> Result<Session, crate::Error> {
        let any = CONTROLTRACE_HANDLE { Value: 0 };
        let properties = control_trace(any, &name, EVENT_TRACE_CONTROL_QUERY)?;
        Ok(Session {
            handle: CONTROLTRACE_HANDLE {
                // SAFETY: every bit pattern of the union is valid as an integer.
                Value: unsafe { properties.props.Wnode.Anonymous1.HistoricalContext },
            },
            name: Box::new(name),
            id: properties.props.Wnode.Guid,
            stop_on_drop: false,
        })
    }

    /// Reads this session's events in real time.
    ///
    /// The session must deliver events in real time: see [`SessionBuilder::new_realtime_mode`] and
    /// [`realtime_event_delivery`](EtwSessionBuilder::realtime_event_delivery). If it doesn't,
    /// opening the trace fails with `ERROR_NOT_SUPPORTED`.
    ///
    /// ```no_run
    /// use etw_helpers::controller::SessionBuilder;
    ///
    /// # let provider_id = windows_sys::core::GUID::from_u128(0);
    /// let session = SessionBuilder::new_realtime_mode("my-session").start()?;
    /// session.enable_provider(&provider_id, 0xFF, 0)?;
    ///
    /// for evt in session.connect_realtime().begin_processing()? {
    ///     println!("event {}", evt?.id());
    /// }
    /// # Ok::<(), etw_helpers::Error>(())
    /// ```
    ///
    /// The trace ends, without an error, when the session stops. That includes when this `Session` is
    /// dropped, so keep it for as long as you want events.
    pub fn connect_realtime(&self) -> TraceBuilder {
        let name = self.query().and_then(|properties| {
            if properties.props.LogFileMode & EVENT_TRACE_REAL_TIME_MODE == 0 {
                return Err(crate::Error::from_win32(ERROR_NOT_SUPPORTED));
            }
            let name = self.name.split(|c| *c == 0).next();
            String::from_utf16(name.unwrap_or_default())
                .map_err(|_| crate::Error::from_hresult(crate::error::E_INVALID_DATA))
        });
        TraceBuilder::new(name, false)
    }

    /// Leaves the session running when the handle is dropped, even after this process exits.
    pub fn detach(mut self) -> Self {
        self.stop_on_drop = false;
        self
    }

    /// Stops the session, whether or not dropping the handle would. Returns its final statistics.
    pub fn stop(self) -> Result<SessionStatistics, crate::Error> {
        // Either way, there's no point in trying again when dropped.
        self.detach().stop_session()
    }

    /// Gets the session's statistics so far, such as how many events it has lost.
    pub fn statistics(&self) -> Result<SessionStatistics, crate::Error> {
        Ok(self.query()?.statistics())
    }

    fn stop_session(&self) -> Result<SessionStatistics, crate::Error> {
        self.query()?;
        let properties = control_trace(self.handle, &self.name, EVENT_TRACE_CONTROL_STOP)?;
        Ok(properties.statistics())
    }

    // Gets the session's properties, after checking that it's still the same session. Everything that
    // uses `handle` must call this first.
    fn query(&self) -> Result<EventTraceProperties, crate::Error> {
        let properties = control_trace(self.handle, &self.name, EVENT_TRACE_CONTROL_QUERY)?;
        if guid_bytes(&properties.props.Wnode.Guid) != guid_bytes(&self.id) {
            return Err(crate::Error::from_win32(ERROR_WMI_INSTANCE_NOT_FOUND));
        }
        Ok(properties)
    }

    /// Enables the provider with GUID `provider_id` in this session, for events at or below
    /// `level` (e.g. `0xFF` for all levels) whose keyword has any of the bits in `keywords`.
    ///
    /// Events with no keyword are always included. If `keywords` is 0, so is every other event.
    /// Enabling a provider again replaces its level and keywords.
    pub fn enable_provider(
        &self,
        provider_id: &GUID,
        level: u8,
        keywords: u64,
    ) -> Result<(), crate::Error> {
        self.query()?;
        unsafe {
            let err = EnableTraceEx2(
                self.handle,
                provider_id,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER,
                level,
                keywords,
                0,
                0,
                std::ptr::null(),
            );
            if err != ERROR_SUCCESS {
                Err(crate::Error::from_win32(err))
            } else {
                Ok(())
            }
        }
    }

    /// Disables the provider with GUID `provider_id` in this session.
    pub fn disable_provider(&self, provider_id: &GUID) -> Result<(), crate::Error> {
        self.query()?;
        unsafe {
            let err = EnableTraceEx2(
                self.handle,
                provider_id,
                EVENT_CONTROL_CODE_DISABLE_PROVIDER,
                0xFF,
                0,
                0,
                0,
                std::ptr::null(),
            );
            if err != ERROR_SUCCESS {
                Err(crate::Error::from_win32(err))
            } else {
                Ok(())
            }
        }
    }
}

#[cfg(test)]
#[allow(non_upper_case_globals)]
mod tests {
    use super::*;

    fn query_log_file_mode(session_name: &str) -> Result<u32, crate::Error> {
        let mut properties = EventTraceProperties::empty_for_query();
        properties.session_name = encode_name(session_name)?;
        let err = unsafe {
            ControlTraceW(
                CONTROLTRACE_HANDLE { Value: 0 },
                properties.session_name.as_ptr(),
                &mut properties.props,
                EVENT_TRACE_CONTROL_QUERY,
            )
        };
        if err != ERROR_SUCCESS {
            return Err(crate::Error::from_win32(err));
        }

        Ok(properties.props.LogFileMode)
    }

    #[test]
    fn paged_pool_by_default() -> Result<(), crate::Error> {
        const test_name: &str = "EtwSession-Rust-Tests-Paged";

        let _h = SessionBuilder::new_buffering_mode(test_name)
            .replace_existing()
            .start()?;

        assert_ne!(
            query_log_file_mode(test_name)? & EVENT_TRACE_USE_PAGED_MEMORY,
            0
        );

        Ok(())
    }

    #[test]
    fn nonpaged_pool() -> Result<(), crate::Error> {
        const test_name: &str = "EtwSession-Rust-Tests-Nonpaged";

        let _h = SessionBuilder::new_buffering_mode(test_name)
            .nonpaged_pool()
            .replace_existing()
            .start()?;

        assert_eq!(
            query_log_file_mode(test_name)? & EVENT_TRACE_USE_PAGED_MEMORY,
            0
        );

        Ok(())
    }

    #[test]
    fn circular_file() -> Result<(), crate::Error> {
        const test_name: &str = "EtwSession-Rust-Tests-Circular";
        let file_name = crate::test_util::etl_path("circular.etl");

        // ETW rejects a circular log file without a maximum size.
        let _h = SessionBuilder::new_file_mode(
            test_name,
            &file_name,
            FileMode::Circular {
                maximum_file_size_in_kilobytes: 1024,
            },
        )
        .replace_existing()
        .start()?;

        assert_ne!(
            query_log_file_mode(test_name)? & EVENT_TRACE_FILE_MODE_CIRCULAR,
            0
        );

        Ok(())
    }
}
