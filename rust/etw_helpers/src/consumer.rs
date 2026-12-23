//! Reading events from log files and real-time sessions.
//!
//! Read a log file with [`Trace::from_file`], a session you started with
//! [`Session::connect_realtime`](crate::controller::Session::connect_realtime), or any other real-time
//! session with [`Trace::from_session`], and loop over the events:
//!
//! ```no_run
//! use etw_helpers::consumer::Trace;
//!
//! for evt in Trace::from_file("sample.etl").begin_processing()? {
//!     let evt = evt?;
//!     println!("event {} from process {}", evt.id(), evt.process_id());
//! }
//! # Ok::<(), etw_helpers::Error>(())
//! ```
//!
//! A [`Trace`] queues copies of its events. To borrow each event from ETW instead, opt in to a
//! [`BorrowedTrace`] with [`TraceBuilder::begin_processing_borrowed`]. Both have blocking and async methods.
//!
//! To handle events on the background thread yourself, implement [`EventProcessor`] and pass it to
//! [`TraceBuilder::begin_processing_with`].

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
