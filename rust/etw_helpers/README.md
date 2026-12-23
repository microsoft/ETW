# Rust helpers for ETW (Event Tracing for Windows)

## Compared to other ETW event consumer crates

There are several other crates that provide ETW functionality, especially for consuming events. Those crates, however,
generally mirror the C API's callback pattern for receiving events, which can be cumbersome to use in Rust. To work around
ProcessTrace's threading model and event record lifetimes, they either invoke the callback on a separate thread, or copy the
entire event into a buffer so it can be sent to a different thread, or both. These are all valid approaches that work well,
but they are not idiomatic Rust.

This crate aims to provide a more idiomatic Rust interface for ETW: a trace is something you loop over, or await events
from. The crate handles the threading and lifetime issues internally. By default, each event is copied once into a queue;
you can opt in to borrowing events straight from ETW's buffers instead, and the borrow checker makes sure that's safe.

```rust
use etw_helpers::consumer::Trace;

fn main() -> Result<(), etw_helpers::Error> {
    for evt in Trace::from_file("trace.etl").begin_processing()? {
        let evt = evt?;
        println!("event {} with {} bytes of payload", evt.id(), evt.user_data().len());
    }
    Ok(())
}
```

## Sessions and traces

ETW has two sides, which this crate keeps apart:

- A **session** collects events from the providers that are enabled in it. It can write them to a log file, deliver them
  in real time, or just keep them in memory. Sessions belong to the system, and can outlive the program that started
  them. See `etw_helpers::controller`.
- A **trace** reads events, from a log file or from a real-time session. See `etw_helpers::consumer`.

You only need a session of your own to collect events. To read a log file, or events from a session that something else
started, a trace is enough.

## Features

- **Reading events** (`etw_helpers::consumer`): `Trace::from_file` / `Trace::from_session` read a `.etl` file or a
  real-time session on a background thread, with blocking and async methods to get its events.
- **Event records**: `EventRecord` has accessors for the event's provider, ID, timestamp and so on, its payload and its
  extended data items. `as_raw()` returns it as an `EVENT_RECORD`, for APIs such as `TdhGetEventInformation`.
  `to_serialized()` / `EventRecord::from_serialized()` convert it to and from bytes in the
  `TDH_SERIALIZED_EVENT_RECORD` format used by `TdhEx1SerializeEventRecord`.
- **Session control** (`etw_helpers::controller`): start sessions with `SessionBuilder` (real-time, log file or in-memory
  buffering), attach to running ones with `Session::attach`, enable and disable providers, and get statistics such
  as how many events were lost.
- **Event processing**: `begin_processing_with()` calls your own `EventProcessor` for each event, directly on the
  background thread.

No Cargo features are enabled by default:

| Cargo feature | Provides |
|---|---|
| `futures` | `Trace::into_stream()`. The other async methods are always available |
| `hotpath` | Profiling instrumentation via [hotpath-rs](https://hotpath.rs); without this feature, hotpath isn't a dependency at all |
| `hotpath-alloc` | `hotpath`, plus per-function allocation tracking |

Win32 types such as `EVENT_RECORD` and `GUID` come from [windows-sys](https://crates.io/crates/windows-sys). Errors are
`etw_helpers::Error`, which wraps an `HRESULT` (`code()`); Win32 error codes are converted with `HRESULT_FROM_WIN32`
(`etw_helpers::hresult_from_win32`). windows-sys GUIDs don't implement `PartialEq`, so compare their fields (`data1`
to `data4`) to check an event's `provider_id()`.

## Usage

Starting or reading ETW sessions requires administrator rights or membership in the "Performance Log Users" group.

For complete, commented programs, see `examples/basic_sync.rs` and `examples/basic_async.rs`, which read `sample.etl`, and
`examples/basic_realtime.rs`, which reads a running real-time session named `SampleSession`:

```powershell
cargo run --example basic_sync
cargo run --example basic_async --features futures
cargo run --example basic_realtime
```

### Reading events from a file

Loop over a trace as above, or call `next()`, which returns `None` once the trace has ended:

```rust
let mut trace = Trace::from_file("trace.etl").buffer_count(4096).begin_processing()?;
while let Some(evt) = trace.next()? {
    println!("event {} from process {}", evt.id(), evt.process_id());
}
```

A background thread reads ahead while you handle each event, and waits once `buffer_count` events (1024 by default) are
queued. The trace takes all the queued events at once, so up to twice that many can be in memory.

### Reading events from a real-time session

Start a session, enable providers in it, and connect a trace to it. The session runs until it's stopped, so `next()`
blocks until there's another event. To do something else while the session is quiet, use `next_timeout()`:

```rust
use etw_helpers::consumer::EventOrTimeout;
use etw_helpers::controller::SessionBuilder;
use std::time::Duration;
use windows_sys::core::GUID;

let provider = GUID::from_u128(0x00000000_0000_0000_0000_000000000000); // Your provider's GUID

// Dropping `session` stops it, which also ends the trace.
let session = SessionBuilder::new_realtime_mode("MySession")
    .replace_existing() // Stop any running session with the same name
    .start()?;
session.enable_provider(&provider, 0xFF, 0)?; // All levels and keywords

let mut trace = session.connect_realtime().begin_processing()?;
while let Some(evt) = trace.next_timeout(Duration::from_secs(5))? {
    if let EventOrTimeout::Event(evt) = evt {
        println!("event {}", evt.id());
    } else {
        println!("no events for 5 seconds; {} lost so far", session.statistics()?.events_lost);
    }
}
```

`SessionBuilder::new_file_mode` starts a session that writes a log file, which can deliver events in real time too.

If something else started the session, all you need is its name: `Trace::from_session("TheirSession")`.

### Ending a trace

A trace ends when its log file has been read to the end, its session stops, or you stop it. If it ends for any other
reason, you get the error once, from `next()` or as the last item of the loop. In particular, a session that doesn't exist
is only reported when you get the first event.

To stop a trace early, just drop it. `stop()` stops it without discarding the events that a real-time session has already
buffered, so keep getting events until there are no more. `stop_and_wait()` waits for the background thread to exit.

### Async

`next_async()` works with any executor. Giving up on it doesn't lose an event, so you can use it in `select!`, or with
your executor's timeout:

```rust
let mut trace = Trace::from_session("MySession").begin_processing()?;
while let Ok(evt) = tokio::time::timeout(Duration::from_secs(5), trace.next_async()).await {
    let Some(evt) = evt? else { break };
    println!("event {}", evt.id());
}
```

With the `futures` feature, `into_stream()` converts a trace into a `futures::Stream`, whose items are `Result`s like those
of a `for` loop.

### Borrowing events

`begin_processing_borrowed()` returns a `BorrowedTrace`, which reads each event straight from the ETW buffer instead of
copying it. It has the same methods as `Trace`, but it isn't an iterator or a stream, because each event borrows the
trace until you move on. The background thread waits while you handle each one. Use `into_owned()` to keep an event:

```rust
let mut trace = Trace::from_file("trace.etl").begin_processing_borrowed()?;
let mut kept = Vec::new();
while let Some(evt) = trace.next()? {
    println!("event {}", evt.id());
    if evt.id() == 1 {
        kept.push(evt.into_owned());
    }
}
```

For typical events this is slower than the default, because handing each event over between threads costs more than copying
it. Use it if:

- memory matters, and your events are large and handled slowly (or use a small `buffer_count`); or
- your events are tens of kilobytes each, where not copying them can be faster. Measure it with your own events.

### Processing events on the background thread

To handle events without passing them to another thread, implement `EventProcessor` and pass it to
`begin_processing_with()`:

```rust
use etw_helpers::consumer::{EventProcessor, EventRecord, Trace};

struct Print;

impl EventProcessor for Print {
    fn on_event(&self, evt: EventRecord<'_>) -> Result<(), etw_helpers::Error> {
        println!("event {}", evt.id());
        Ok(()) // An error stops the trace
    }
}

let trace = Trace::from_file("trace.etl").begin_processing_with(Print)?;
trace.wait()?; // Until the whole file has been read
```

`begin_processing_with()` returns a `ProcessorTrace`, which stops the trace when dropped. `wait_timeout()` and
`stop_and_wait()` wait for it too.

### Profiling

The `profile` example reads a steady stream of events with the blocking and async methods and prints a
[hotpath](https://hotpath.rs) report with function timings and per-thread CPU usage:

```powershell
cargo run --release --example profile --features hotpath
```

Each run lasts `PROFILE_SECONDS` (default 10) per phase at `PROFILE_EVENTS_PER_SECOND` (default 50000). Use
`--features hotpath-alloc` to include allocations.
