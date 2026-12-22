# Rust helpers for ETW (Event Tracing for Windows)

## Compared to other ETW event consumer crates

There are several other crates that provide ETW functionality, especially for consuming events. Those crates, however,
generally mirror the C API's callback pattern for receiving events, which can be cumbersome to use in Rust. To work around
ProcessTrace's threading model and event record lifetimes, they either invoke the callback on a separate thread, or copy the
entire event into a buffer so it can be sent to a different thread, or both. These are all valid approaches that work well,
but they are not idiomatic Rust.

This crate aims to provide a more idiomatic Rust interface for ETW by offering event consumers that can be iterated over
with a simple loop, or async waited on. The crate will handle the threading and lifetime issues internally. By default,
each event is copied once into a queue; you can opt in to borrowing events straight from ETW's buffers instead, and the
borrow checker makes sure that's safe.

## Features

The event consumers (`EtwEventWaiter` and `EtwEventWaiterBorrowed`) synchronize between the ETW
thread and the caller through Win32 SRW locks and condition variables (plus a `Waker` for async APIs), without needing
any channel crate.

| Feature | Enabled by default | Provides |
|---|---|---|
| `std` | yes | Everything that needs the standard library, which every feature below implies. Without it, the crate is `no_std` (it still needs `alloc`) and only the blocking consumers are available. (The ProcessTrace thread still uses `std` internally for now.) |
| `futures` | yes | Async APIs that work with any executor: `EventIteratorAsync` and `EventWaiterAsync` on both `EtwEventWaiter` and `EtwEventWaiterBorrowed`, plus `IntoEventStream` on `EtwEventWaiter` |
| `hotpath` | no | Profiling instrumentation via [hotpath-rs](https://hotpath.rs); without this feature, hotpath isn't a dependency at all |
| `hotpath-alloc` | no | `hotpath`, plus per-function allocation tracking |

Everything else is available regardless of features. Session control is in `etw_helpers::controller`, and reading events
(including the traits below) in `etw_helpers::consumer`:

- **Session control**: start sessions with `SessionBuilder` (file or in-memory buffering mode, optionally with real-time
  delivery), attach to running ones with `get_existing_session`, and enable or disable providers. A
  `ControlTraceHandle` stops its session when dropped, unless you call `manual_stop()`.
- **Event processing**: `EventConsumer::from_file` / `from_session` consume a `.etl` file or a real-time session on a
  background thread, returning an `EventTrace` with the consumer's APIs. Underneath, `ProcessTraceHandle` passes events
  to any `EventProcessor`; implement one yourself to handle raw `EVENT_RECORD`s directly on the ETW thread.
- **Event records**: `EventRecord` exposes the header, payload and extended data items without copying. Call
  `into_owned()` to keep an event, or `serialize()` / `EventRecord::from_serialized()` to convert it to and from bytes in
  the `TDH_SERIALIZED_EVENT_RECORD` format used by `TdhEx1SerializeEventRecord`.

Win32 types such as `EVENT_RECORD` and `GUID` come from [windows-sys](https://crates.io/crates/windows-sys). Errors are
`etw_helpers::Error`, which wraps an `HRESULT` (`code()`); Win32 error codes are converted with `HRESULT_FROM_WIN32`
(`etw_helpers::hresult_from_win32`). windows-sys GUIDs don't implement `PartialEq`, so compare their fields (`data1`
to `data4`) to check an event's `ProviderId`.

The consumers' APIs are trait methods, so import the traits (`use etw_helpers::consumer::prelude::*;` imports them all):

| Trait | Methods | Implemented by |
|---|---|---|
| `EventConsumer` | `from_file()` / `from_session()`, which start a trace and return an `EventTrace` | every consumer |
| `EventIterator` | lending `next()` | `EtwEventWaiter`, `EtwEventWaiterBorrowed` |
| `EventIteratorAsync` | lending `async` `next_async()` | `EtwEventWaiter`, `EtwEventWaiterBorrowed` (with `futures`) |
| `EventWaiter` | `wait_for_single_event`, `wait_for_single_event_timeout` | `EtwEventWaiter`, `EtwEventWaiterBorrowed` |
| `EventWaiterAsync` | `wait_for_single_event_async`, `wait_for_single_event_async_timeout` | `EtwEventWaiter`, `EtwEventWaiterBorrowed` (with `futures`) |
| `IntoEventStream` | `into_stream()`, a `futures::Stream` of owned events | `EtwEventWaiter` (with `futures`) |

An `EventTrace<C>` owns the background thread and implements each of these traits (and `IntoIterator`) that its
consumer `C` does. Dropping it stops the trace, and `stop()` stops it without dropping the consumer (a real-time trace still delivers its
buffered events); `stop_and_wait()` also waits for the thread and returns ProcessTrace's
result. The iterator from `into_iter()` and the stream from `into_stream()` own the trace in turn, and have
`stop_and_wait()` too.

The waiter comes in two kinds:

- `EtwEventWaiter::new(event_buffer_count)`, the default choice, copies each event into a queue of up to
  `event_buffer_count` events, so ProcessTrace only waits when the queue is full. It takes the whole queue at once, so
  up to twice that many events can be in memory. Its events are always
  owned (`evt.is_owned()`), so it also converts into a standard `Iterator` (`into_iter()`, or a `for` loop) and, for the
  async ones, a `futures::Stream` (`into_stream()`).
- `EtwEventWaiter::new_borrowed_events()` opts in to an `EtwEventWaiterBorrowed`, which lends each event straight from the
  ETW buffer, with no copies. ProcessTrace waits until you move on to the next event, and the borrow checker rejects
  holding an event across calls to `next()`. See [Borrowing events](#borrowing-events) for when to use it.

Every consumer can also be created with a timeout (`new_with_timeout(event_buffer_count, timeout)` and
`new_borrowed_events_with_timeout(timeout)`), which returns it wrapped in `WithTimeout<C>`. It's used the same way, but it gives up waiting for an event after
the timeout: `next()`, `into_iter()`, `into_stream()` and the `wait_for_single_event*` closures then get
`EventOrTimeout::Timeout` instead of `EventOrTimeout::Event(evt)`. That way, a real-time session that receives no events
can't block `next()` until something else stops the session. The traits' `Event`/`Item` types are `EventRecord` for
plain consumers and `EventOrTimeout` for timed ones.

## Usage

Starting or consuming ETW sessions requires administrator rights or membership in the "Performance Log Users" group.

For complete, commented programs, see `examples/basic_sync.rs` (owned events in a `for` loop, and borrowed events) and
`examples/basic_async.rs` (a `futures::Stream` of owned events, and borrowed events), which read `sample.etl`, and
`examples/basic_realtime.rs` (reading a running real-time session named `SampleSession` with timeouts):

```powershell
cargo run --example basic_sync
cargo run --example basic_async
cargo run --example basic_realtime
```

### Reading events from a log file

```rust
use etw_helpers::consumer::prelude::*;
use etw_helpers::consumer::EtwEventWaiter;

fn main() -> Result<(), etw_helpers::Error> {
    // Reads the file on a background thread, which queues copies of up to 1024 events for the waiter.
    let mut waiter = EventConsumer::from_file("trace.etl", EtwEventWaiter::new(1024))?;

    // next() returns None once the end of the file is reached.
    let mut kept = Vec::new();
    while let Some(evt) = waiter.next() {
        let header = evt.get_event_header();
        println!("event {} with {} bytes of payload", header.EventDescriptor.Id, evt.get_user_data().len());

        // Events from next() are tied to the waiter; detach the ones you want to keep. That
        // doesn't copy them again.
        if header.EventDescriptor.Id == 1 {
            kept.push(evt.into_owned());
        }
    }
    println!("kept {} events", kept.len());

    // Waits for the background thread and reports any error that stopped it reading the file.
    waiter.stop_and_wait()
}
```

Instead of `next()`, you can handle one event at a time with a closure. Returning `false` stops the trace. With a
timeout (which overrides any timeout the waiter was created with), the closure gets `EventOrTimeout::Timeout` if no event
arrives in time, and you can do other work before waiting again:

```rust
use etw_helpers::consumer::{EventOrTimeout, EventWaiter};

loop {
    let result = waiter.wait_for_single_event_timeout(Duration::from_secs(5), |evt| {
        match evt {
            EventOrTimeout::Event(evt) => println!("event {}", evt.get_event_header().EventDescriptor.Id),
            EventOrTimeout::Timeout => println!("no events for 5 seconds"),
        }
        true // keep going
    });
    if result.is_err() {
        break; // ProcessTrace has completed
    }
}
```

A trace of owned events is also a standard iterator, so it works in a `for` loop, and its events can be kept without
calling `into_owned()`:

```rust
let waiter = EventConsumer::from_file("trace.etl", EtwEventWaiter::new(1024))?;

// Ends once ProcessTrace has completed.
let mut events = waiter.into_iter();
for evt in &mut events {
    println!("event {}", evt.get_event_header().EventDescriptor.Id);
}

// The loop also ends if the trace fails; this reports the error.
events.stop_and_wait()?;
```

`for evt in waiter` works too, but then a failed trace looks the same as one that ended normally.

### Borrowing events

`EtwEventWaiter::new_borrowed_events()` reads each event straight from the ETW buffer instead of copying it. ETW waits
while you handle each one:

```rust
let mut waiter = EventConsumer::from_file("trace.etl", EtwEventWaiter::new_borrowed_events())?;
while let Some(evt) = waiter.next() {
    let record = evt.as_raw(); // Some(&EVENT_RECORD)
}
```

For typical events this is slower than the default, because handing each event over between threads costs more than copying
it. Use it if:

- you need the original `EVENT_RECORD`, for APIs such as `TdhGetEventInformation` (`as_raw()` returns `None` for owned
  events);
- memory matters, and your events are large and handled slowly (or use a small `event_buffer_count`); or
- your events are tens of kilobytes each, where not copying them can be faster. Measure it with your own events.

### Async

With the `futures` feature, both waiters offer a lending `next_async()` as an `async fn`
(`EventIteratorAsync`) and the async closure API (`EventWaiterAsync`, alongside their blocking APIs).
`into_stream()` (`IntoEventStream`) turns a trace of owned events into a `futures::Stream`. As with the iterator, call
its `stop_and_wait()` once it ends to find out whether the trace failed.
Timeouts use [futures-timer](https://crates.io/crates/futures-timer), so they don't
depend on a particular executor.

```rust
use etw_helpers::consumer::prelude::*;
use etw_helpers::consumer::EtwEventWaiter;

let mut waiter = EventConsumer::from_file("trace.etl", EtwEventWaiter::new(1024))?;

while let Some(evt) = waiter.next_async().await {
    println!("event {}", evt.get_event_header().EventDescriptor.Id);
}

waiter.stop_and_wait()?;
```

### Consuming a real-time session

To receive events as they are logged, start a session with real-time delivery and use
`EventConsumer::from_session` instead of `from_file`. A real-time trace runs until it is stopped, so `next()` keeps
waiting for new events:

```rust
use etw_helpers::controller::{FileMode, SessionBuilder};
use windows_sys::core::GUID;

const SESSION_NAME: &str = "MyTraceSession";
let provider = GUID::from_u128(0x00000000_0000_0000_0000_000000000000); // Your provider's GUID

// Log to trace.etl and also deliver events in real time. Dropping `session` stops it.
let session = SessionBuilder::new_file_mode(SESSION_NAME, "trace.etl", FileMode::Sequential)
    .realtime_event_delivery()
    .start(true)?; // true: replace a running session with the same name
session.enable_provider(&provider, 0xFF)?; // 0xFF: all levels

let mut waiter = EventConsumer::from_session(SESSION_NAME, EtwEventWaiter::new(1024))?;
```

### Profiling

The `profile` example runs a steady stream of events through the blocking and async consumers and prints a
[hotpath](https://hotpath.rs) report with function timings and per-thread CPU usage:

```powershell
cargo run --release --example profile --features hotpath
```

Each run lasts `PROFILE_SECONDS` (default 10) per phase at `PROFILE_EVENTS_PER_SECOND` (default 50000). Use
`--features hotpath-alloc` to include allocations.
