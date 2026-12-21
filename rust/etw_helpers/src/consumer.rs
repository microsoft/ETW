//! Reading events from log files and real-time sessions.
//!
//! Consume a trace with one of the event consumers: open a log file or real-time session with
//! [`EventConsumer::from_file`] or [`EventConsumer::from_session`], then read events through the
//! returned [`EventTrace`] with the consumer traits ([`EventIterator`], [`EventWaiter`], and their
//! async versions). Import them all with the [`prelude`].
//!
//! The consumers are [`EtwEventWaiter`] (lends each event), [`EtwEventWaiterOwned`] (queues copies
//! of events) and `EtwEventAsyncStream` (a lending async stream, with the `futures` feature).
//!
//! To handle raw events on the ProcessTrace thread yourself, implement [`EventProcessor`] and pass
//! it to [`ProcessTraceHandle`].

mod event_record;
mod event_trace;
mod event_waiter;
mod lock;
mod processtrace;
mod raw;
#[cfg(test)]
mod shared_tests;

/// The consumer traits, whose methods the consumers' APIs are:
/// `use etw_helpers::consumer::prelude::*;`.
pub mod prelude {
    #[cfg(feature = "futures")]
    pub use super::IntoEventStream;
    pub use super::{
        EventConsumer, EventIterator, EventIteratorAsync, EventWaiter, EventWaiterAsync,
    };
}

pub use event_record::*;
pub use event_trace::{EventTrace, EventTraceIntoIter};
pub use event_waiter::*;
pub use processtrace::*;
#[cfg(feature = "futures")]
pub use raw::EtwEventAsyncStream;
pub use raw::{EtwEventWaiter, EtwEventWaiterOwned};
