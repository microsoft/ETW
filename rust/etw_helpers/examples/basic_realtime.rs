//! A basic example of reading events from a real-time session, using timeouts so the program stays
//! responsive while the session is quiet. See `basic_sync.rs` for reading log files.
//!
//! ```powershell
//! cargo run --example basic_realtime
//! ```
//!
//! Reads events from a running real-time session named `SampleSession`, which this example
//! doesn't create. For example, start one with
//! `logman start SampleSession -p Microsoft-Windows-Kernel-Process -rt -ets`, and stop it with
//! `logman stop SampleSession -ets`. If the session doesn't exist, getting the first event fails
//! with `ERROR_WMI_INSTANCE_NOT_FOUND`, and the example exits with it. Reading a real-time session
//! requires administrator rights or membership in the "Performance Log Users" group.
//!
//! To start a session from Rust instead, use `etw_helpers::controller::SessionBuilder`, and read from
//! it with `Session::connect_realtime()`.

use std::time::{Duration, Instant};

use etw_helpers::consumer::{EventOrTimeout, Trace};

const SESSION_NAME: &str = "SampleSession";

// How long to wait for each event before doing something else.
const TIMEOUT: Duration = Duration::from_secs(1);

// How long to read events for.
const DURATION: Duration = Duration::from_secs(10);

fn main() -> Result<(), etw_helpers::Error> {
    // Connect to the running session and start processing its events on a background thread, which
    // queues copies of them. To borrow events from ETW instead, use `begin_processing_borrowed()`.
    let mut trace = Trace::from_session(SESSION_NAME).begin_processing()?;

    let start = Instant::now();
    let mut count = 0;
    let mut stopping = false;
    // A real-time session has no end, so `next()` would block until another event arrives.
    // `next_timeout()` returns `EventOrTimeout::Timeout` after a second instead. Both return `None`
    // once the trace has stopped.
    while let Some(evt) = trace.next_timeout(TIMEOUT)? {
        if let EventOrTimeout::Event(evt) = evt {
            count += 1;
            if count <= 3 {
                println!("{evt:?}");
            }
        } else {
            // The session is still running, so we can do other work here and then wait again.
            println!("No events in the last second");
        }

        // A real-time trace still delivers the events ETW has already buffered after it's stopped,
        // so keep going until there are no more. To discard them, just drop the trace.
        if !stopping && start.elapsed() > DURATION {
            trace.stop();
            stopping = true;
        }
    }
    println!("Read {count} events");

    Ok(())
}
