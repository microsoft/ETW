//! A basic example of reading events from a log file with the blocking consumers:
//! first iterating over owned copies of the events with a `for` loop, then opting in to borrowing
//! each event straight from ETW's buffers. See `basic_async.rs` for the async consumers.
//!
//! ```powershell
//! cargo run --example basic_sync
//! ```
//!
//! Reads `sample.etl` from the current directory; any ETW log file works, such as one recorded
//! with Windows Performance Recorder (`wpr`). If the file doesn't exist, opening it fails and the
//! example exits with that error.

use etw_helpers::consumer::EtwEventWaiter;
// The consumer APIs are trait methods, so import the traits: `EventConsumer` provides
// `from_file()`, and `EventIterator` provides `next()`.
use etw_helpers::consumer::{EventConsumer, EventIterator, EventRecord};

const FILE_NAME: &str = "sample.etl";

fn main() -> Result<(), etw_helpers::Error> {
    read_owned_events()?;
    read_borrowed_events()?;
    Ok(())
}

/// Owned events are copied out of ETW's buffers into a queue, so ETW can keep reading the file
/// while you handle earlier events, and the events can be kept without copying them again.
fn read_owned_events() -> Result<(), etw_helpers::Error> {
    // The waiter queues copies of up to 1024 events. ETW only waits for you when the queue is full.
    let consumer = EtwEventWaiter::new(1024);

    // Open the log file and start reading it on a background thread. The returned trace owns the
    // background thread, and has the same methods as the `EtwEventWaiter`.
    let waiter = EventConsumer::from_file(FILE_NAME, consumer)?;

    let mut count = 0;
    let mut largest: Option<EventRecord<'static>> = None;
    // A trace of owned events converts into a standard iterator, so it works with `for` loops and
    // iterator combinators. The loop ends once the whole file has been read. Looping over
    // `&mut events` keeps the iterator, so we can check for errors afterwards.
    let mut events = waiter.into_iter();
    for evt in &mut events {
        count += 1;

        // Owned events don't borrow anything, so they can be kept as they are.
        if largest
            .as_ref()
            .is_none_or(|largest| evt.get_user_data().len() > largest.get_user_data().len())
        {
            largest = Some(evt);
        }
    }
    println!("Read {count} owned events");
    if let Some(evt) = &largest {
        print_event("largest", evt);
    }

    // Stop the trace and wait for the background thread to exit. The loop also ends if ETW fails to
    // read the whole file, and this reports the error. (Dropping `events` also stops the trace, but
    // without waiting or reporting errors.)
    events.stop_and_wait()
}

/// Borrowed events are read straight from ETW's buffers, without copying, but ETW waits while you
/// handle each one. For typical small events that's slower than copying them, so only opt in to it if
/// you need the original `EVENT_RECORD` (`as_raw()`), or your events are large.
fn read_borrowed_events() -> Result<(), etw_helpers::Error> {
    // Open the log file and start reading it on a background thread, as above, but lend each event
    // to its caller instead of queueing copies.
    let mut waiter = EventConsumer::from_file(FILE_NAME, EtwEventWaiter::new_borrowed_events())?;

    let mut count = 0;
    let mut kept = Vec::new();
    // `next()` blocks until the next event arrives, and returns `None` once the whole file has
    // been read.
    while let Some(evt) = waiter.next() {
        count += 1;
        if count <= 3 {
            print_event("borrowed", &evt);
        }

        // The event borrows `waiter`, so it can't be kept past this loop iteration (the compiler
        // enforces this). To keep an event, copy it with `into_owned()`.
        if kept.len() < 10 {
            kept.push(evt.into_owned());
        }
    }
    println!(
        "Read {count} borrowed events, and kept copies of {}",
        kept.len()
    );

    // As above, report any error that stopped ETW from reading the whole file.
    waiter.stop_and_wait()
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
