//! A basic example of reading events from a log file with the async consumers: first with a
//! standard `futures::Stream` of owned events, then opting in to borrowing each event straight from
//! ETW's buffers. See
//! `basic_sync.rs` for the blocking consumers.
//!
//! ```powershell
//! cargo run --example basic_async
//! ```
//!
//! Reads `sample.etl` from the current directory; any ETW log file works, such as one recorded
//! with Windows Performance Recorder (`wpr`). If the file doesn't exist, opening it fails and the
//! example exits with that error.

use etw_helpers::consumer::{EtwEventWaiter, EventRecord};
// The consumer APIs are trait methods, so import the traits. The prelude has them all, including
// `EventConsumer` (`from_file()`), `EventIteratorAsync` (`next_async()`),
// and `IntoEventStream` (`into_stream()`).
use etw_helpers::consumer::prelude::*;
// `StreamExt` provides the standard stream combinators, such as `fold`.
use futures::StreamExt;

const FILE_NAME: &str = "sample.etl";

fn main() -> Result<(), etw_helpers::Error> {
    // The async consumers work with any executor. This example uses the simple one from the
    // `futures` crate, which runs the future to completion on the current thread.
    futures::executor::block_on(async {
        read_owned_stream().await?;
        read_borrowed_events().await
    })
}

/// Owned events are copied out of ETW's buffers into a queue, so they can be delivered as a
/// standard `futures::Stream`.
async fn read_owned_stream() -> Result<(), etw_helpers::Error> {
    // The waiter queues copies of up to 1024 events. ETW only waits for you when the queue is full.
    let consumer = EtwEventWaiter::new(1024);

    // Open the log file and start reading it on a background thread. The returned trace owns the
    // background thread, and has the same methods as the `EtwEventWaiter`.
    let waiter = EventConsumer::from_file(FILE_NAME, consumer)?;

    // `into_stream()` converts the trace into a `futures::Stream` of owned events, which ends once
    // the whole file has been read. Here, `fold` counts the events and their payload bytes;
    // `by_ref()` keeps the stream, so we can check for errors afterwards.
    let mut events = waiter.into_stream();
    let (count, payload_bytes) = events
        .by_ref()
        .fold((0, 0), |(count, bytes), evt| async move {
            (count + 1, bytes + evt.get_user_data().len())
        })
        .await;
    println!("Read {count} owned events with {payload_bytes} bytes of payload in total");

    // Stop the trace and wait for the background thread to exit. The stream also ends if ETW fails
    // to read the whole file, and this reports the error; ETW has already finished, so it doesn't
    // block for long. (Dropping `events` also stops the trace, but without waiting or reporting
    // errors.)
    events.stop_and_wait()
}

/// Borrowed events are read straight from ETW's buffers, without copying, but ETW waits while you
/// handle each one. For typical small events that's slower than copying them, so only opt in to it if
/// you need the original `EVENT_RECORD` (`as_raw()`), or your events are large.
async fn read_borrowed_events() -> Result<(), etw_helpers::Error> {
    // Open the log file and start reading it on a background thread, as above, but lend each event
    // to its caller instead of queueing copies.
    let mut stream = EventConsumer::from_file(FILE_NAME, EtwEventWaiter::new_borrowed_events())?;

    let mut count = 0;
    // `next_async().await` waits for the next event, and returns `None` once the whole file has
    // been read. Each event borrows `stream`, so it can't be kept past this loop iteration (copy
    // it with `into_owned()` to keep it). That's also why this isn't a `futures::Stream`, whose
    // items can't borrow from the stream.
    while let Some(evt) = stream.next_async().await {
        count += 1;
        if count <= 3 {
            print_event("borrowed", &evt);
        }
    }
    println!("Read {count} borrowed events");

    // As above, report any error that stopped ETW from reading the whole file.
    stream.stop_and_wait()
}

/// Prints a summary of an event: its provider, ID and payload size.
fn print_event(label: &str, evt: &EventRecord) {
    let header = evt.get_event_header();
    // windows-sys GUIDs don't implement `Display`, so format the provider ID by hand.
    let id = header.ProviderId;
    let d = id.data4;
    let provider = format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        id.data1, id.data2, id.data3, d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]
    );
    println!(
        "{label}: provider {provider}, event ID {}, {} bytes of payload",
        header.EventDescriptor.Id,
        evt.get_user_data().len()
    );
}
