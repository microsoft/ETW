//! A basic example of reading events from a log file: first looping over owned copies of the events,
//! then opting in to borrowing each event straight from ETW's buffers. See `basic_async.rs` for the
//! async version.
//!
//! ```powershell
//! cargo run --example basic_sync
//! ```
//!
//! Reads `sample.etl` from the current directory; any ETW log file works, such as one recorded
//! with Windows Performance Recorder (`wpr`). If the file doesn't exist, opening it fails and the
//! example exits with that error.

use etw_helpers::consumer::{EventRecord, Trace};

const FILE_NAME: &str = "sample.etl";

fn main() -> Result<(), etw_helpers::Error> {
    read_owned_events()?;
    read_borrowed_events()
}

/// By default, events are copied out of ETW's buffers into a queue, so a background thread can keep
/// reading the file while you handle earlier events, and you can keep the events for as long as you
/// like.
fn read_owned_events() -> Result<(), etw_helpers::Error> {
    // Open the log file and start reading it on a background thread, which queues up to 1024 events
    // (the default). The thread stops when the trace is dropped.
    let trace = Trace::from_file(FILE_NAME)
        .buffer_count(1024)
        .begin_processing()?;

    let mut count = 0;
    let mut largest: Option<EventRecord<'static>> = None;
    // A trace is a standard iterator, which ends once the whole file has been read. If ETW fails to
    // read the file, the last item is the error.
    for evt in trace {
        let evt = evt?;
        count += 1;

        if largest
            .as_ref()
            .is_none_or(|largest| evt.user_data().len() > largest.user_data().len())
        {
            largest = Some(evt);
        }
    }
    println!("Read {count} owned events");
    if let Some(evt) = largest {
        println!("largest: {evt:?}");
    }

    Ok(())
}

/// Borrowed events are read straight from ETW's buffers, without copying, but the background thread
/// waits while you handle each one. For typical small events that's slower than copying them, so only
/// opt in to it if your events are large.
fn read_borrowed_events() -> Result<(), etw_helpers::Error> {
    let mut trace = Trace::from_file(FILE_NAME).begin_processing_borrowed()?;

    let mut count = 0;
    let mut kept = Vec::new();
    // Borrowed events can't be the items of an iterator, so call `next()` instead. It returns `None`
    // once the whole file has been read.
    while let Some(evt) = trace.next()? {
        count += 1;
        if count <= 3 {
            println!("borrowed: {evt:?}");
        }

        // The event borrows `trace`, so it can't be kept past this loop iteration (the compiler
        // enforces this). To keep an event, copy it with `into_owned()`.
        if kept.len() < 10 {
            kept.push(evt.into_owned());
        }
    }
    println!(
        "Read {count} borrowed events, and kept copies of {}",
        kept.len()
    );

    Ok(())
}
