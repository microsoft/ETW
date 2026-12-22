//! Functional tests for `EtwEventWaiter` and `EtwEventWaiterBorrowed` (blocking and async).

#![cfg_attr(not(feature = "futures"), allow(dead_code, unused_imports))]

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_WMI_INSTANCE_NOT_FOUND;
use windows_sys::core::GUID;

#[cfg(feature = "futures")]
use crate::consumer::IntoEventStream;
use crate::consumer::event_waiter::sealed::{Connect, SealedToken};
use crate::consumer::{
    EtwEventWaiter, EtwEventWaiterBorrowed, EventConsumer, EventIterator, EventIteratorAsync,
    EventOrTimeout, EventProcessor, EventRecord, EventTrace, EventWaiter, EventWaiterAsync,
    ProcessTraceHandle,
};
use crate::controller::{ControlTraceHandle, FileMode, SessionBuilder};
use crate::error::{E_CANCELLED, S_OK, hresult_from_win32};
use crate::test_util::{guid_eq, wait_until_enabled};

const WAIT: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(50);

/// Adapts a closure for a timed wait, failing the test if the wait times out.
fn no_timeout<F>(f: F) -> impl FnOnce(EventOrTimeout<'_>) -> bool
where
    F: FnOnce(EventRecord<'_>) -> bool,
{
    move |evt| match evt {
        EventOrTimeout::Event(evt) => f(evt),
        EventOrTimeout::Timeout => panic!("timed out waiting for an event"),
    }
}

/// `wait_for_single_event_timeout` with a timeout (failing if it times out), or
/// `wait_for_single_event` without.
trait WaitExt: for<'a> EventWaiter<Event<'a> = EventRecord<'a>> {
    fn wait(
        &mut self,
        timeout: Option<Duration>,
        f: impl FnOnce(EventRecord) -> bool,
    ) -> Result<(), crate::Error> {
        match timeout {
            Some(timeout) => self.wait_for_single_event_timeout(timeout, no_timeout(f)),
            None => self.wait_for_single_event(f),
        }
    }
}

impl<W: for<'a> EventWaiter<Event<'a> = EventRecord<'a>>> WaitExt for W {}

/// A real-time session (backed by a file) with a registered TraceLogging provider enabled.
struct RealtimeSession {
    name: String,
    provider_guid: GUID,
    provider: Pin<Box<tracelogging_dynamic::Provider>>,
    _session: ControlTraceHandle,
}

impl RealtimeSession {
    fn start(test: &str) -> Result<Self, crate::Error> {
        let name = format!("EtwConsumer-Rust-Tests-{test}");
        let provider = register_provider(test);
        let provider_guid = GUID::from_u128(provider.id().to_u128());

        let session = SessionBuilder::new_file_mode(
            &name,
            &crate::test_util::etl_path(&format!("{test}.etl")),
            FileMode::Sequential,
        )
        .realtime_event_delivery()
        .start(true)?;
        session.enable_provider(&provider_guid, 0xFF)?;

        Ok(RealtimeSession {
            name,
            provider_guid,
            provider,
            _session: session,
        })
    }

    /// Writes one event per keyword, once the session has enabled the provider.
    fn write(&self, keywords: &[u64]) {
        wait_until_enabled(&self.provider);

        let mut eb = tracelogging_dynamic::EventBuilder::new();
        for &keyword in keywords {
            eb.reset("test event", tracelogging::Level::LogAlways, keyword, 0);
            assert_eq!(eb.write(&self.provider, None, None), 0);
        }
    }
}

fn register_provider(test: &str) -> Pin<Box<tracelogging_dynamic::Provider>> {
    let provider = Box::pin(tracelogging_dynamic::Provider::new(
        &format!("{test}_test"),
        &tracelogging_dynamic::Provider::options(),
    ));
    unsafe {
        provider.as_ref().register();
    }
    provider
}

/// Writes events with keywords `1..=count` to a new log file and returns its name and the
/// events' provider ID.
fn write_events_to_file(test: &str, count: u64) -> Result<(String, GUID), crate::Error> {
    let file_name = crate::test_util::etl_path(&format!("{test}.etl"));
    let provider = register_provider(test);
    let provider_guid = GUID::from_u128(provider.id().to_u128());

    let session = SessionBuilder::new_file_mode(
        &format!("EtwConsumer-Rust-Tests-{test}"),
        &file_name,
        FileMode::Sequential,
    )
    .start(true)?;
    session.enable_provider(&provider_guid, 0xFF)?;
    wait_until_enabled(&provider);

    let mut eb = tracelogging_dynamic::EventBuilder::new();
    for keyword in 1..=count {
        eb.reset("test event", tracelogging::Level::LogAlways, keyword, 0);
        assert_eq!(eb.write(&provider, None, None), 0);
    }

    Ok((file_name, provider_guid)) // Dropping `session` stops it, flushing and closing the file
}

struct CallbackObserver<P> {
    processor: P,
    returned: std::sync::mpsc::SyncSender<()>,
}

impl<P: EventProcessor> EventProcessor for CallbackObserver<P> {
    fn on_event_raw(
        &self,
        evt: &windows_sys::Win32::System::Diagnostics::Etw::EVENT_RECORD,
    ) -> Result<(), crate::Error> {
        let result = self.processor.on_event_raw(evt);
        let _ = self.returned.try_send(());
        result
    }

    fn complete(&self, err: crate::Error) {
        self.processor.complete(err);
    }
}

fn idle_owned_trace(
    test: &str,
) -> Result<(RealtimeSession, EventTrace<EtwEventWaiter>), crate::Error> {
    let session = RealtimeSession::start(test)?;
    let mut consumer = EtwEventWaiter::new(16);
    let (returned, rx) = std::sync::mpsc::sync_channel(1);
    let thread = ProcessTraceHandle::from_session(
        &session.name,
        CallbackObserver {
            processor: consumer.take_processor(SealedToken::new()),
            returned,
        },
    )?
    .process_trace()?;
    let trace = EventTrace::new(consumer, thread);
    session.write(&[1]);
    // Cancel only after the processor returned, with no pending or future events to notice it.
    rx.recv_timeout(WAIT).expect("callback did not return");
    Ok((session, trace))
}

fn assert_took<T>(min: Duration, f: impl FnOnce() -> T) -> T {
    let start = std::time::Instant::now();
    let result = f();
    let elapsed = start.elapsed();
    assert!(elapsed >= min, "returned after {elapsed:?}");
    assert!(elapsed < WAIT, "returned after {elapsed:?}");
    result
}

fn is_ours(evt: &EventRecord<'_>, session: &RealtimeSession, keyword: u64) -> bool {
    let header = evt.get_event_header();
    guid_eq(&header.ProviderId, &session.provider_guid) && header.EventDescriptor.Keyword == keyword
}

fn run_wait_for_single_event_timeout<W>(test: &str, new: impl Fn() -> W) -> Result<(), crate::Error>
where
    W: EventConsumer + for<'a> EventWaiter<Event<'a> = EventRecord<'a>>,
{
    fn assert_times_out(waiter: &mut impl EventWaiter, keep_going: bool) {
        let start = std::time::Instant::now();
        let mut timed_out = false;
        waiter
            .wait_for_single_event_timeout(SHORT, |evt| {
                assert!(matches!(evt, EventOrTimeout::Timeout), "no event expected");
                timed_out = true;
                keep_going
            })
            .expect("a timeout isn't an error");
        assert!(timed_out);
        assert!(start.elapsed() >= SHORT);
    }

    // Before the trace starts, the waiter holds its own processor, so no event can arrive.
    assert_times_out(&mut new(), true);

    let session = RealtimeSession::start(test)?;
    let mut waiter = EventConsumer::from_session(&session.name, new())?;
    assert_times_out(&mut waiter, true);

    // The trace is still running after a timeout, so waiting again receives later events.
    session.write(&[1]);
    waiter.wait(Some(WAIT), |evt| {
        assert!(guid_eq(
            &evt.get_event_header().ProviderId,
            &session.provider_guid
        ));
        true
    })?;

    // Returning `false` on a timeout stops the trace, like returning it for an event.
    assert_times_out(&mut waiter, false);
    session.write(&[2]);
    waiter
        .wait(Some(WAIT), |_| panic!("trace was cancelled"))
        .unwrap_err();
    let _ = waiter.stop_and_wait();

    Ok(())
}

fn run_timed_wait<W>(test: &str, new: impl Fn(Duration) -> W) -> Result<(), crate::Error>
where
    W: EventConsumer + for<'a> EventWaiter<Event<'a> = EventOrTimeout<'a>>,
{
    let mut timed_out = false;
    assert_took(SHORT, || {
        new(SHORT).wait_for_single_event(|evt| {
            timed_out = matches!(evt, EventOrTimeout::Timeout);
            true
        })
    })?;
    assert!(timed_out);

    let session = RealtimeSession::start(test)?;
    let mut waiter = EventConsumer::from_session(&session.name, new(WAIT))?;

    // A timeout passed to the wait overrides the waiter's.
    let mut timed_out = false;
    assert_took(SHORT, || {
        waiter.wait_for_single_event_timeout(SHORT, |evt| {
            timed_out = matches!(evt, EventOrTimeout::Timeout);
            true
        })
    })?;
    assert!(timed_out);

    session.write(&[1]);
    let mut received = false;
    waiter.wait_for_single_event(|evt| {
        received = matches!(evt, EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1));
        true
    })?;
    assert!(received);

    let _ = waiter.stop_and_wait();
    Ok(())
}

fn run_timed_next<W>(test: &str, new: impl Fn(Duration) -> W) -> Result<(), crate::Error>
where
    W: EventConsumer + 'static + for<'a> EventIterator<Item<'a> = EventOrTimeout<'a>>,
{
    let mut waiter = new(SHORT);
    let evt = assert_took(SHORT, || {
        waiter
            .next()
            .map(|evt| matches!(evt, EventOrTimeout::Timeout))
    });
    assert_eq!(evt, Some(true));

    let session = RealtimeSession::start(test)?;
    let mut waiter = EventConsumer::from_session(&session.name, new(SHORT))?;
    let evt = assert_took(SHORT, || {
        waiter
            .next()
            .map(|evt| matches!(evt, EventOrTimeout::Timeout))
    });
    assert_eq!(evt, Some(true));

    session.write(&[1]);
    let start = std::time::Instant::now();
    loop {
        match waiter.next().expect("the trace is still running") {
            EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1) => break,
            _ => assert!(start.elapsed() < WAIT, "no event received"),
        }
    }

    waiter.stop();
    while waiter.next().is_some() {
        assert!(start.elapsed() < WAIT, "the trace didn't stop");
    }

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[cfg(feature = "futures")]
async fn run_timed_wait_async<W>(
    test: &str,
    new: impl Fn(Duration) -> W,
) -> Result<(), crate::Error>
where
    W: EventConsumer + for<'a> EventWaiterAsync<Event<'a> = EventOrTimeout<'a>>,
{
    let start = std::time::Instant::now();
    let mut timed_out = false;
    new(SHORT)
        .wait_for_single_event_async(|evt| {
            timed_out = matches!(evt, EventOrTimeout::Timeout);
            true
        })
        .await?;
    assert!(timed_out);
    assert!((SHORT..WAIT).contains(&start.elapsed()));

    let session = RealtimeSession::start(test)?;
    let mut waiter = EventConsumer::from_session(&session.name, new(WAIT))?;

    let start = std::time::Instant::now();
    let mut timed_out = false;
    waiter
        .wait_for_single_event_async_timeout(SHORT, |evt| {
            timed_out = matches!(evt, EventOrTimeout::Timeout);
            true
        })
        .await?;
    assert!(timed_out);
    assert!((SHORT..WAIT).contains(&start.elapsed()));

    session.write(&[1]);
    let mut received = false;
    waiter
        .wait_for_single_event_async(|evt| {
            received = matches!(evt, EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1));
            true
        })
        .await?;
    assert!(received);

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[cfg(feature = "futures")]
async fn run_timed_next_async<W>(
    test: &str,
    new: impl Fn(Duration) -> W,
) -> Result<(), crate::Error>
where
    W: EventConsumer + 'static + for<'a> EventIteratorAsync<Item<'a> = EventOrTimeout<'a>>,
{
    let session = RealtimeSession::start(test)?;
    let mut waiter = EventConsumer::from_session(&session.name, new(SHORT))?;
    let start = std::time::Instant::now();
    assert!(matches!(
        waiter.next_async().await,
        Some(EventOrTimeout::Timeout)
    ));
    assert!((SHORT..WAIT).contains(&start.elapsed()));

    session.write(&[1]);
    let start = std::time::Instant::now();
    loop {
        match waiter
            .next_async()
            .await
            .expect("the trace is still running")
        {
            EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1) => break,
            _ => assert!(start.elapsed() < WAIT, "no event received"),
        }
    }

    waiter.stop();
    while waiter.next_async().await.is_some() {
        assert!(start.elapsed() < WAIT, "the trace didn't stop");
    }

    let _ = waiter.stop_and_wait();
    Ok(())
}

// --- Lent blocking tests ---

#[test]
fn wait_for_single_event_timeout() -> Result<(), crate::Error> {
    run_wait_for_single_event_timeout("Timeout-Lent", EtwEventWaiter::new_borrowed_events)
}

#[test]
fn consume_event() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("ConsumeEvent")?;
    let provider_guid = session.provider_guid;

    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    session.write(&[1, 2, 2]);

    waiter.wait(Some(WAIT), |evt| {
        // Give the ETW thread a chance to reuse the event's buffers if the callback returned early.
        std::thread::sleep(Duration::from_millis(200));

        let event_header = evt.get_event_header();
        assert!(guid_eq(&event_header.ProviderId, &provider_guid));
        assert_eq!(event_header.EventDescriptor.Keyword, 1u64);
        true
    })?;

    waiter.wait(None, |evt| {
        let event_header = evt.get_event_header();
        assert!(guid_eq(&event_header.ProviderId, &provider_guid));
        assert_eq!(event_header.EventDescriptor.Keyword, 2u64);
        false
    })?;

    assert!(waiter.wait(None, |_| true).is_err());

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn panicking_handler_releases_event() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("PanicRelease")?;
    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    session.write(&[1, 1]);

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        waiter.wait(Some(WAIT), |_| panic!("handler panicked"))
    }));
    assert!(panicked.is_err());

    waiter.wait(Some(WAIT), |_| true).unwrap_err();
    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn stop_file_trace() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("StopFile", 200)?;

    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new_borrowed_events())?;
    waiter.wait(Some(WAIT), |_| true)?;
    waiter.stop();

    let mut after_stop = 0;
    while waiter
        .wait(Some(WAIT), |evt| {
            if guid_eq(&evt.get_event_header().ProviderId, &provider_guid) {
                after_stop += 1;
            }
            true
        })
        .is_ok()
    {}
    assert!(
        after_stop <= 1,
        "{after_stop} events were delivered after stopping"
    );

    let err = waiter
        .stop_and_wait()
        .expect_err("stopping a file trace early should cancel ProcessTrace");
    assert_eq!(err.code(), E_CANCELLED);
    Ok(())
}

#[test]
fn stop_file_trace_unblocks_blocked_callbacks() -> Result<(), crate::Error> {
    let (file_name, _) = write_events_to_file("StopUnblocks", 200)?;

    // Lent: take one event (leaving `slot == Slot::Lent`), then stop without calling `next()`.
    let mut lent = EventConsumer::from_file(&file_name, EtwEventWaiter::new_borrowed_events())?;
    assert!(lent.next().is_some());
    lent.stop();
    assert_eq!(lent.wait_finished(WAIT), Some(E_CANCELLED));
    let _ = lent.stop_and_wait();

    // Owned: capacity 1 fills immediately and blocks `OwnedProcessor`; stop must unblock it.
    let mut owned = EventConsumer::from_file(&file_name, EtwEventWaiter::new(1))?;
    assert!(owned.next().is_some());
    owned.stop();
    assert_eq!(owned.wait_finished(WAIT), Some(E_CANCELLED));
    let _ = owned.stop_and_wait();

    Ok(())
}

#[test]
fn iterate() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("Iterate")?;
    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    session.write(&[1; 5]);

    let mut count = 0;
    while let Some(evt) = waiter.next() {
        assert!(guid_eq(
            &evt.get_event_header().ProviderId,
            &session.provider_guid
        ));
        count += 1;
        if count == 1 {
            waiter.stop();
        }
    }
    assert!((1..=5).contains(&count), "received {count} events");

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn timed_wait() -> Result<(), crate::Error> {
    run_timed_wait(
        "TimedWait-Lent",
        EtwEventWaiter::new_borrowed_events_with_timeout,
    )
}

#[test]
fn timed_next() -> Result<(), crate::Error> {
    run_timed_next(
        "TimedNext-Lent",
        EtwEventWaiter::new_borrowed_events_with_timeout,
    )
}

// Stopping can close the trace before the background thread has called ProcessTrace.
#[test]
fn stop_session_immediately() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("StopImmediately")?;
    for _ in 0..20 {
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?
            .stop_and_wait()?;
    }
    Ok(())
}

// --- Owned blocking tests ---

#[test]
fn owned_wait_for_single_event_timeout() -> Result<(), crate::Error> {
    run_wait_for_single_event_timeout("Timeout-Owned", || EtwEventWaiter::new(16))
}

#[test]
fn owned_events_are_queued() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("Owned", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;

    assert_eq!(waiter.wait_finished(WAIT), Some(S_OK));

    let mut keywords = Vec::new();
    let err = loop {
        let received = waiter.wait(Some(WAIT), |evt| {
            assert!(evt.is_owned());
            let header = evt.get_event_header();
            if guid_eq(&header.ProviderId, &provider_guid) {
                keywords.push(header.EventDescriptor.Keyword);
            }
            true
        });
        if let Err(err) = received {
            break err;
        }
    };
    assert_eq!(keywords, [1, 2, 3]);
    assert_eq!(err.code(), S_OK);

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn stop_after_file_complete_preserves_queued_events() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("StopAfterComplete", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;

    assert_eq!(waiter.wait_finished(WAIT), Some(S_OK));
    // Stopping an already-completed trace must be a no-op and preserve unread queued events.
    waiter.stop();

    let mut keywords = Vec::new();
    while let Some(evt) = waiter.next() {
        let header = evt.get_event_header();
        if guid_eq(&header.ProviderId, &provider_guid) {
            keywords.push(header.EventDescriptor.Keyword);
        }
    }
    assert_eq!(keywords, [1, 2, 3]);

    waiter.stop_and_wait()?;
    Ok(())
}

#[test]
fn owned_events_cancel() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("OwnedCancel")?;
    let provider_guid = session.provider_guid;

    let mut waiter = EventConsumer::from_session(&session.name, EtwEventWaiter::new(1))?;
    session.write(&[1, 1, 1]);

    let ours = AtomicBool::new(false);
    while !ours.load(Ordering::Relaxed) {
        waiter.wait(Some(WAIT), |evt| {
            assert!(evt.is_owned());
            let is_ours = guid_eq(&evt.get_event_header().ProviderId, &provider_guid);
            ours.store(is_ours, Ordering::Relaxed);
            !is_ours
        })?;
    }

    waiter.wait(Some(WAIT), |_| true).unwrap_err();
    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn owned_events_cancel_when_idle() -> Result<(), crate::Error> {
    for (variant, timeout) in [("Untimed", None), ("Timed", Some(WAIT))] {
        let (session, mut waiter) = idle_owned_trace(&format!("OwnedCancelIdle-{variant}"))?;
        waiter.wait(timeout, |evt| {
            assert!(evt.is_owned());
            assert!(guid_eq(
                &evt.get_event_header().ProviderId,
                &session.provider_guid
            ));
            false
        })?;

        waiter
            .wait(Some(WAIT), |_| panic!("trace was cancelled"))
            .unwrap_err();
        let _ = waiter.stop_and_wait();
    }
    Ok(())
}

#[test]
fn owned_panicking_handler_stops_trace() -> Result<(), crate::Error> {
    let (_session, mut waiter) = idle_owned_trace("OwnedPanic")?;

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        waiter.wait(Some(WAIT), |_| panic!("handler panicked"))
    }));
    assert!(panicked.is_err());

    waiter.wait(Some(WAIT), |_| true).unwrap_err();
    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn owned_panicking_handler_discards_queue() -> Result<(), crate::Error> {
    let (file_name, _) = write_events_to_file("OwnedPanicQueue", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;
    assert_eq!(waiter.wait_finished(WAIT), Some(S_OK));

    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        waiter.wait(Some(WAIT), |_| panic!("handler panicked"))
    }));
    assert!(panicked.is_err());

    waiter
        .wait(Some(WAIT), |_| panic!("queued events were discarded"))
        .unwrap_err();
    let _ = waiter.stop_and_wait();
    Ok(())
}

#[test]
fn iterate_owned() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("IterateOwned", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;

    let mut keywords = Vec::new();
    while let Some(evt) = waiter.next() {
        assert!(evt.is_owned());
        let header = evt.get_event_header();
        if guid_eq(&header.ProviderId, &provider_guid) {
            keywords.push(header.EventDescriptor.Keyword);
        }
    }
    assert_eq!(keywords, [1, 2, 3]);

    waiter.stop_and_wait()?;
    Ok(())
}

#[test]
fn into_iter() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("IntoIter", 3)?;
    let waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(1))?;

    let events: Vec<EventRecord<'static>> = waiter.into_iter().collect();
    let keywords: Vec<u64> = events
        .iter()
        .map(EventRecord::get_event_header)
        .filter(|header| guid_eq(&header.ProviderId, &provider_guid))
        .map(|header| header.EventDescriptor.Keyword)
        .collect();
    assert_eq!(keywords, [1, 2, 3]);
    Ok(())
}

// Opening a session that doesn't exist only fails once ProcessTrace runs, which ends the iterator.
#[test]
fn into_iter_reports_trace_result() -> Result<(), crate::Error> {
    let mut iter =
        EventConsumer::from_session("EtwConsumer-Rust-Tests-Missing", EtwEventWaiter::new(16))?
            .into_iter();
    assert_eq!(iter.by_ref().count(), 0);
    assert_eq!(
        iter.stop_and_wait().unwrap_err().code(),
        hresult_from_win32(ERROR_WMI_INSTANCE_NOT_FOUND)
    );

    let (file_name, _) = write_events_to_file("IntoIterResult", 200)?;
    let mut iter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?.into_iter();
    assert!(iter.by_ref().count() >= 200);
    iter.stop_and_wait()?;

    // Stopping early must unblock a callback waiting for room in the queue.
    let mut iter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(1))?.into_iter();
    assert!(iter.next().is_some());
    assert_eq!(iter.stop_and_wait().unwrap_err().code(), E_CANCELLED);
    Ok(())
}

#[test]
fn owned_timed_wait() -> Result<(), crate::Error> {
    run_timed_wait("TimedWait-Owned", |timeout| {
        EtwEventWaiter::new_with_timeout(16, timeout)
    })
}

#[test]
fn owned_timed_next() -> Result<(), crate::Error> {
    run_timed_next("TimedNext-Owned", |timeout| {
        EtwEventWaiter::new_with_timeout(16, timeout)
    })
}

#[test]
fn timed_into_iter() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("TimedIntoIter")?;
    let mut iter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_with_timeout(16, SHORT))?
            .into_iter();

    let evt = assert_took(SHORT, || iter.next());
    assert!(matches!(evt, Some(EventOrTimeout::Timeout)));

    session.write(&[1]);
    let start = std::time::Instant::now();
    let found = iter.any(|evt| {
        assert!(start.elapsed() < WAIT, "no event received");
        matches!(evt, EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1))
    });
    assert!(found);
    Ok(())
}

// --- Async tests ---

// Compile-time check: events can move between threads, and be held across an await in a spawned task.
#[allow(dead_code)]
fn events_are_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<EventRecord<'_>>();
    check::<EventOrTimeout<'_>>();
}

// Compile-time check: async waits, lending `next_async()`, and owned streams are `Send`.
#[cfg(feature = "futures")]
#[allow(dead_code)]
fn async_is_send<'a>(
    waiter: &'a mut EtwEventWaiterBorrowed,
    waiter2: &'a mut EtwEventWaiterBorrowed,
    owned: EtwEventWaiter,
    trace: EventTrace<EtwEventWaiter>,
) -> (impl Send + 'a, impl Send + 'a, impl Send, impl Send) {
    (
        EventWaiterAsync::wait_for_single_event_async(waiter, |_| true),
        EventIteratorAsync::next_async(waiter2),
        IntoEventStream::into_stream(owned),
        IntoEventStream::into_stream(trace),
    )
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn wait_for_single_event_async_timeout() -> Result<(), crate::Error> {
    async fn assert_times_out(waiter: &mut impl EventWaiterAsync, keep_going: bool) {
        let start = std::time::Instant::now();
        let mut timed_out = false;
        waiter
            .wait_for_single_event_async_timeout(SHORT, |evt| {
                assert!(matches!(evt, EventOrTimeout::Timeout), "no event expected");
                timed_out = true;
                keep_going
            })
            .await
            .expect("a timeout isn't an error");
        assert!(timed_out);
        assert!(start.elapsed() >= SHORT);
    }

    assert_times_out(&mut EtwEventWaiter::new_borrowed_events(), true).await;

    let session = RealtimeSession::start("TimeoutAsync")?;
    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    assert_times_out(&mut waiter, true).await;

    session.write(&[1]);
    waiter
        .wait_for_single_event_async_timeout(
            WAIT,
            no_timeout(|evt| {
                assert!(guid_eq(
                    &evt.get_event_header().ProviderId,
                    &session.provider_guid
                ));
                true
            }),
        )
        .await?;

    assert_times_out(&mut waiter, false).await;
    session.write(&[2]);
    waiter
        .wait_for_single_event_async_timeout(WAIT, |_| panic!("trace was cancelled"))
        .await
        .unwrap_err();
    let _ = waiter.stop_and_wait();
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn consume_event_async() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("ConsumeEventAsync")?;
    let provider_guid = session.provider_guid;

    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    session.write(&[1, 2, 3]);

    waiter
        .wait_for_single_event_async_timeout(
            WAIT,
            no_timeout(|evt| {
                let event_header = evt.get_event_header();
                assert!(guid_eq(&event_header.ProviderId, &provider_guid));
                assert_eq!(event_header.EventDescriptor.Keyword, 1u64);
                true
            }),
        )
        .await?;

    waiter
        .wait_for_single_event_async(|evt| {
            let event_header = evt.get_event_header();
            assert!(guid_eq(&event_header.ProviderId, &provider_guid));
            assert_eq!(event_header.EventDescriptor.Keyword, 2u64);
            false
        })
        .await?;

    waiter
        .wait_for_single_event_async_timeout(WAIT, |_| panic!("trace was cancelled"))
        .await
        .unwrap_err();

    let _ = waiter.stop_and_wait();
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn timed_wait_async() -> Result<(), crate::Error> {
    run_timed_wait_async(
        "TimedWaitAsync-Lent",
        EtwEventWaiter::new_borrowed_events_with_timeout,
    )
    .await
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn lent_next_async_events() -> Result<(), crate::Error> {
    let session = RealtimeSession::start("StreamEvents")?;
    let provider_guid = session.provider_guid;

    let mut waiter =
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_borrowed_events())?;
    session.write(&[1, 1, 1]);

    let mut kept = Vec::new();
    while let Some(evt) = waiter.next_async().await {
        if !guid_eq(&evt.get_event_header().ProviderId, &provider_guid) {
            continue;
        }
        let ext_count = evt.get_extended_data_items().count();

        let serialized = EventRecord::from_serialized(evt.serialize())?;
        assert!(guid_eq(
            &serialized.get_event_header().ProviderId,
            &provider_guid
        ));
        assert_eq!(serialized.get_user_data(), evt.get_user_data());
        assert_eq!(serialized.get_extended_data_items().count(), ext_count);

        kept.push((ext_count, evt.into_owned()));

        if kept.len() == 1 {
            waiter.stop();
        }
    }

    let _ = waiter.stop_and_wait();

    assert!(
        (1..=3).contains(&kept.len()),
        "received {} events",
        kept.len()
    );
    for (ext_count, evt) in kept {
        assert!(
            ext_count > 0,
            "TraceLogging events carry schema extended data"
        );
        assert!(guid_eq(&evt.get_event_header().ProviderId, &provider_guid));
        assert_eq!(evt.get_extended_data_items().count(), ext_count);
    }

    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn lent_next_async_ends_when_trace_completes() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("StreamComplete", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new_borrowed_events())?;

    let mut keywords = Vec::new();
    while let Some(evt) = waiter.next_async().await {
        let header = evt.get_event_header();
        if guid_eq(&header.ProviderId, &provider_guid) {
            keywords.push(header.EventDescriptor.Keyword);
        }
    }
    assert_eq!(keywords, [1, 2, 3]);

    waiter.stop_and_wait()?;
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn lent_timed_next_async() -> Result<(), crate::Error> {
    run_timed_next_async(
        "TimedNextAsync-Lent",
        EtwEventWaiter::new_borrowed_events_with_timeout,
    )
    .await
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn owned_events_async() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("OwnedAsync", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;

    let mut keywords = Vec::new();
    let err = loop {
        let received = waiter
            .wait_for_single_event_async_timeout(
                WAIT,
                no_timeout(|evt| {
                    assert!(evt.is_owned());
                    let header = evt.get_event_header();
                    if guid_eq(&header.ProviderId, &provider_guid) {
                        keywords.push(header.EventDescriptor.Keyword);
                    }
                    true
                }),
            )
            .await;
        if let Err(err) = received {
            break err;
        }
    };
    assert_eq!(keywords, [1, 2, 3]);
    assert_eq!(err.code(), S_OK);

    waiter.stop_and_wait()?;
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn owned_events_cancel_when_idle_async() -> Result<(), crate::Error> {
    for (variant, timed) in [("Untimed", false), ("Timed", true)] {
        let (session, mut waiter) = idle_owned_trace(&format!("OwnedCancelIdleAsync-{variant}"))?;
        let cancel = |evt: EventRecord<'_>| {
            assert!(evt.is_owned());
            assert!(guid_eq(
                &evt.get_event_header().ProviderId,
                &session.provider_guid
            ));
            false
        };
        if timed {
            waiter
                .wait_for_single_event_async_timeout(WAIT, no_timeout(cancel))
                .await?;
        } else {
            waiter.wait_for_single_event_async(cancel).await?;
        }

        waiter
            .wait_for_single_event_async_timeout(WAIT, |_| panic!("trace was cancelled"))
            .await
            .unwrap_err();
        let _ = waiter.stop_and_wait();
    }
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn iterate_owned_async() -> Result<(), crate::Error> {
    let (file_name, provider_guid) = write_events_to_file("IterateOwnedAsync", 3)?;
    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;

    let mut keywords = Vec::new();
    while let Some(evt) = waiter.next_async().await {
        assert!(evt.is_owned());
        let header = evt.get_event_header();
        if guid_eq(&header.ProviderId, &provider_guid) {
            keywords.push(header.EventDescriptor.Keyword);
        }
    }
    assert_eq!(keywords, [1, 2, 3]);

    waiter.stop_and_wait()?;
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn into_stream() -> Result<(), crate::Error> {
    use futures::StreamExt;

    let (file_name, provider_guid) = write_events_to_file("IntoStream", 3)?;
    let waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new(1))?;

    let keywords: Vec<u64> = waiter
        .into_stream()
        .filter_map(|evt| async move {
            let header = evt.get_event_header();
            guid_eq(&header.ProviderId, &provider_guid).then_some(header.EventDescriptor.Keyword)
        })
        .collect()
        .await;
    assert_eq!(keywords, [1, 2, 3]);
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn into_stream_reports_trace_result() -> Result<(), crate::Error> {
    use futures::StreamExt;

    const MISSING: &str = "EtwConsumer-Rust-Tests-MissingAsync";
    let not_found = hresult_from_win32(ERROR_WMI_INSTANCE_NOT_FOUND);

    let mut stream = EventConsumer::from_session(MISSING, EtwEventWaiter::new(16))?.into_stream();
    assert!(stream.next().await.is_none());
    assert_eq!(stream.stop_and_wait().unwrap_err().code(), not_found);

    let timed = EtwEventWaiter::new_with_timeout(16, WAIT);
    let mut stream = EventConsumer::from_session(MISSING, timed)?.into_stream();
    assert!(stream.next().await.is_none());
    assert_eq!(stream.stop_and_wait().unwrap_err().code(), not_found);

    let (file_name, _) = write_events_to_file("IntoStreamResult", 3)?;
    let mut stream = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?.into_stream();
    assert!(stream.by_ref().count().await >= 3);
    stream.stop_and_wait()
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn owned_timed_wait_async() -> Result<(), crate::Error> {
    run_timed_wait_async("TimedWaitAsync-Owned", |timeout| {
        EtwEventWaiter::new_with_timeout(16, timeout)
    })
    .await
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn owned_timed_next_async() -> Result<(), crate::Error> {
    run_timed_next_async("TimedNextAsync-Owned", |timeout| {
        EtwEventWaiter::new_with_timeout(16, timeout)
    })
    .await
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn timed_into_stream() -> Result<(), crate::Error> {
    use futures::StreamExt;

    let session = RealtimeSession::start("TimedIntoStream")?;
    let mut stream = std::pin::pin!(
        EventConsumer::from_session(&session.name, EtwEventWaiter::new_with_timeout(16, SHORT))?
            .into_stream()
    );

    let start = std::time::Instant::now();
    assert!(matches!(stream.next().await, Some(EventOrTimeout::Timeout)));
    assert!((SHORT..WAIT).contains(&start.elapsed()));

    session.write(&[1]);
    let start = std::time::Instant::now();
    while let Some(evt) = stream.next().await {
        if matches!(evt, EventOrTimeout::Event(evt) if is_ours(&evt, &session, 1)) {
            return Ok(());
        }
        assert!(start.elapsed() < WAIT, "no event received");
    }
    panic!("the stream ended without the event");
}

// Overflowing timeouts (such as `Duration::MAX`) must be treated as infinite, never panicking.
#[cfg(feature = "futures")]
#[tokio::test]
async fn async_max_duration_timeout_does_not_panic() -> Result<(), crate::Error> {
    let (file_name, _) = write_events_to_file("MaxTimeout", 1)?;

    let mut waiter = EventConsumer::from_file(&file_name, EtwEventWaiter::new_borrowed_events())?;
    waiter
        .wait_for_single_event_async_timeout(Duration::MAX, |evt| {
            assert!(matches!(evt, EventOrTimeout::Event(_)));
            false
        })
        .await?;
    let _ = waiter.stop_and_wait();

    let mut timed = EventConsumer::from_file(
        &file_name,
        EtwEventWaiter::new_borrowed_events_with_timeout(Duration::MAX),
    )?;
    assert!(matches!(
        timed.next_async().await,
        Some(EventOrTimeout::Event(_))
    ));
    let _ = timed.stop_and_wait();

    Ok(())
}

// With `prelude::*` in scope, `next()` and `next_async()` are unambiguous on both waiters.
#[cfg(feature = "futures")]
#[tokio::test]
async fn prelude_next_is_unambiguous() -> Result<(), crate::Error> {
    use crate::consumer::prelude::*;

    let (file_name, _) = write_events_to_file("PreludeNext", 2)?;

    let mut lent = EventConsumer::from_file(&file_name, EtwEventWaiter::new_borrowed_events())?;
    assert!(lent.next().is_some());
    assert!(lent.next_async().await.is_some());
    let _ = lent.stop_and_wait();

    let mut owned = EventConsumer::from_file(&file_name, EtwEventWaiter::new(16))?;
    assert!(owned.next().is_some());
    assert!(owned.next_async().await.is_some());
    let _ = owned.stop_and_wait();
    Ok(())
}
