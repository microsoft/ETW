//! Reading events from log files and real-time sessions.
//!
//! Open a log file with [`Trace::open_file`] or a real-time session with [`Trace::open_session`],
//! then loop over its events:
//!
//! ```no_run
//! use etw_helpers::consumer::Trace;
//!
//! for evt in Trace::open_file("sample.etl").start()? {
//!     let evt = evt?;
//!     println!("event {} from process {}", evt.id(), evt.process_id());
//! }
//! # Ok::<(), etw_helpers::Error>(())
//! ```
//!
//! A [`Trace`] queues copies of its events. To borrow each event from ETW instead, opt in to a
//! [`BorrowedTrace`] with [`TraceBuilder::start_borrowed`]. Both have blocking and async methods.
//!
//! To handle events on the background thread yourself, implement [`EventProcessor`] and pass it to
//! [`TraceBuilder::start_with`].

mod event_record;
mod lock;
mod processtrace;
mod receiver;
#[cfg(test)]
mod tests;
mod trace;

pub use event_record::*;
pub use processtrace::*;
pub use trace::*;
