//! Reading events from log files and real-time sessions.
//!
//! Consume a trace with one of the event consumers: open a log file or real-time session with
//! [`EventConsumer::from_file`] or [`EventConsumer::from_session`], then read events through the
//! returned [`EventTrace`] with the consumer traits ([`EventIterator`], [`EventWaiter`], and their
//! async versions). Import them all with the [`prelude`].
//!
//! The consumer to use by default is [`EtwEventWaiter`], which queues copies of events. To borrow
//! each event from ETW instead, opt in to [`EtwEventWaiterBorrowed`] with
//! [`EtwEventWaiter::new_borrowed_events`]. Both support blocking APIs and, with the `futures` feature, async APIs.
//!
//! To handle raw events on the ProcessTrace thread yourself, implement [`EventProcessor`] and pass
//! it to [`ProcessTraceHandle`].

mod event_record;
mod event_trace;
mod event_waiter;
mod lock;
mod processtrace;
#[cfg(test)]
mod tests;
mod waiter;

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
#[cfg(feature = "futures")]
pub use event_trace::EventTraceStream;
pub use event_trace::{EventTrace, EventTraceIntoIter};
pub use event_waiter::*;
pub use processtrace::*;
pub use waiter::{EtwEventWaiter, EtwEventWaiterBorrowed};
#[cfg(feature = "futures")]
pub use waiter::{OwnedStream, TimedOwnedStream};
