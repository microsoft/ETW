//! Profiling workload: writes a steady stream of events to real-time ETW sessions and reads them with
//! `Trace` (queued copies) and `BorrowedTrace` (lent events), with both blocking and async methods.
//!
//! ```powershell
//! cargo run --release --example profile --features hotpath
//! ```
//!
//! Each phase runs for `PROFILE_SECONDS` (default 10) at `PROFILE_EVENTS_PER_SECOND`
//! (default 50000), long enough for hotpath's 250 ms thread CPU samples to average out
//! (Windows accounts thread CPU time in ~15.6 ms ticks).
//!
//! Needs rights to start ETW sessions (admin or Performance Log Users).

use std::hint::black_box;
use std::pin::Pin;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use etw_helpers::consumer::{EventRecord, Trace, TraceBuilder};
use etw_helpers::controller::{ControlTraceHandle, SessionBuilder};
use futures::executor::block_on;

const EVENT_BUFFER_COUNT: usize = 64;
// Real-time delivery of the first events can take a couple of seconds (buffer flush timer).
const TIMEOUT: Duration = Duration::from_secs(10);

type Provider = Pin<Box<tracelogging_dynamic::Provider>>;

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn event_count() -> usize {
    (env_or("PROFILE_SECONDS", 10) * env_or("PROFILE_EVENTS_PER_SECOND", 50_000)) as usize
}

fn start_session(name: &str) -> Result<(ControlTraceHandle, Provider), etw_helpers::Error> {
    let provider = Box::pin(tracelogging_dynamic::Provider::new(
        "etw_helpers_profile",
        &tracelogging_dynamic::Provider::options(),
    ));
    unsafe {
        provider.as_ref().register();
    }
    let provider_guid = windows_sys::core::GUID::from_u128(provider.id().to_u128());

    let session = SessionBuilder::new_realtime_mode(name)
        .buffer_size_kb(512)
        .buffer_counts(32, 64)
        .replace_existing()
        .start()?;
    session.enable_provider(&provider_guid, 0xFF, 0)?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while !provider.enabled(tracelogging::Level::LogAlways, 0) {
        assert!(Instant::now() < deadline, "provider was never enabled");
        std::thread::sleep(Duration::from_millis(10));
    }

    Ok((session, provider))
}

// Writes `count` events at a steady rate, then stops the session once the reader is done (or
// `TIMEOUT` later, since real-time delivery can drop events), which ends the trace and so unblocks a
// reader still waiting for events. Returns how many events the session lost.
fn spawn_writer(
    provider: Provider,
    session: ControlTraceHandle,
    count: usize,
    done_rx: mpsc::Receiver<()>,
) -> JoinHandle<Result<u32, etw_helpers::Error>> {
    let rate = env_or("PROFILE_EVENTS_PER_SECOND", 50_000) as f64;
    std::thread::spawn(move || {
        let mut eb = tracelogging_dynamic::EventBuilder::new();
        let start = Instant::now();
        let mut written = 0;
        while written < count {
            // Catch up on every event due so far, so coarse sleeps don't lower the rate.
            let due = ((start.elapsed().as_secs_f64() * rate) as usize).min(count);
            for i in written..due {
                eb.reset("profile event", tracelogging::Level::LogAlways, 1, 0);
                eb.add_u32("index", i as u32, tracelogging::OutType::Default, 0);
                eb.add_str8(
                    "payload",
                    "the quick brown fox jumps over the lazy dog",
                    tracelogging::OutType::Default,
                    0,
                );
                eb.write(&provider, None, None);
            }
            written = due;
            std::thread::sleep(Duration::from_millis(1));
        }

        let _ = done_rx.recv_timeout(TIMEOUT);
        Ok(session.stop()?.events_lost)
    })
}

// Alternates between keeping and serializing events.
fn handle(evt: EventRecord<'_>, index: usize) {
    if index.is_multiple_of(2) {
        black_box(evt.into_owned());
    } else {
        black_box(EventRecord::from_serialized(&evt.to_serialized()).ok());
    }
}

// Reads up to `$count` events, and evaluates to how many there were. A macro because `Trace` and
// `BorrowedTrace` have the same methods, but no trait in common.
macro_rules! read_events {
    ($trace:expr, $count:expr, $next:ident $($await:tt)*) => {{
        let mut trace = $trace?;
        let mut received = 0;
        while received < $count {
            let Some(evt) = trace.$next()$($await)*? else {
                break;
            };
            handle(evt, received);
            received += 1;
        }
        trace.stop_and_wait()?;
        Ok(received)
    }};
}

fn run(
    label: &str,
    read: impl FnOnce(TraceBuilder, usize) -> Result<usize, etw_helpers::Error>,
) -> Result<(), etw_helpers::Error> {
    const SESSION_NAME: &str = "EtwConsumer-Rust-Profile";
    let count = event_count();
    let (session, provider) = start_session(SESSION_NAME)?;
    let (done_tx, done_rx) = mpsc::channel();
    let writer = spawn_writer(provider, session, count, done_rx);

    let trace = Trace::open_session(SESSION_NAME).buffer_count(EVENT_BUFFER_COUNT);
    let received = read(trace, count)?;

    let _ = done_tx.send(());
    let lost = writer.join().expect("writer thread panicked")?;
    println!("{label}: received {received} of {count} events ({lost} lost)");
    Ok(())
}

#[cfg_attr(feature = "hotpath", hotpath::main)]
fn main() -> Result<(), etw_helpers::Error> {
    run("sync  owned", |trace, count| {
        read_events!(trace.start(), count, next)
    })?;
    run("sync  borrowed", |trace, count| {
        read_events!(trace.start_borrowed(), count, next)
    })?;
    run("async owned", |trace, count| {
        block_on(async { read_events!(trace.start(), count, next_async.await) })
    })?;
    run("async borrowed", |trace, count| {
        block_on(async { read_events!(trace.start_borrowed(), count, next_async.await) })
    })
}
