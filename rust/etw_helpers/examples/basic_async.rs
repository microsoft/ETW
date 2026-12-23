//! A basic example of reading events from a log file asynchronously: first as a standard
//! `futures::Stream` of owned events, then opting in to borrowing each event straight from ETW's
//! buffers. See `basic_sync.rs` for the blocking version.
//!
//! ```powershell
//! cargo run --example basic_async --features futures
//! ```
//!
//! Reads `sample.etl` from the current directory; any ETW log file works, such as one recorded
//! with Windows Performance Recorder (`wpr`). If the file doesn't exist, opening it fails and the
//! example exits with that error.

use etw_helpers::consumer::Trace;
// `TryStreamExt` provides combinators for streams of `Result`s, such as `try_fold`.
use futures::TryStreamExt;

const FILE_NAME: &str = "sample.etl";

fn main() -> Result<(), etw_helpers::Error> {
    // The async methods work with any executor. This example uses the simple one from the `futures`
    // crate, which runs the future to completion on the current thread.
    futures::executor::block_on(async {
        read_owned_events().await?;
        read_borrowed_events().await
    })
}

/// By default, events are copied out of ETW's buffers into a queue, so they can be delivered as a
/// standard `futures::Stream`.
async fn read_owned_events() -> Result<(), etw_helpers::Error> {
    // Open the log file and start reading it on a background thread, which queues up to 1024 events
    // (the default). The thread stops when the trace or its stream is dropped.
    let trace = Trace::from_file(FILE_NAME)
        .buffer_count(1024)
        .begin_processing()?;

    // The stream ends once the whole file has been read. If ETW fails to read the file, its last
    // item is the error, which `try_fold` returns. To get one event at a time without a stream,
    // call `trace.next_async().await`, as below.
    let (count, payload_bytes) = trace
        .into_stream()
        .try_fold((0, 0), |(count, bytes), evt| async move {
            Ok((count + 1, bytes + evt.user_data().len()))
        })
        .await?;
    println!("Read {count} owned events with {payload_bytes} bytes of payload in total");

    Ok(())
}

/// Borrowed events are read straight from ETW's buffers, without copying, but the background thread
/// waits while you handle each one. For typical small events that's slower than copying them, so only
/// opt in to it if your events are large.
async fn read_borrowed_events() -> Result<(), etw_helpers::Error> {
    let mut trace = Trace::from_file(FILE_NAME).begin_processing_borrowed()?;

    let mut count = 0;
    // Each event borrows `trace`, so it can't be kept past this loop iteration (copy it with
    // `into_owned()` to keep it). That's also why this isn't a `futures::Stream`, whose items can't
    // borrow from the stream.
    while let Some(evt) = trace.next_async().await? {
        count += 1;
        if count <= 3 {
            println!("borrowed: {evt:?}");
        }
    }
    println!("Read {count} borrowed events");

    Ok(())
}
