//! Functional tests for `Trace`, `BorrowedTrace` and `EventProcessor`, using live ETW sessions.

use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_SUPPORTED, ERROR_WMI_INSTANCE_NOT_FOUND,
};
use windows_sys::Win32::System::Diagnostics::Etw::TdhGetEventInformation;
use windows_sys::core::GUID;

use crate::consumer::{
    BorrowedTrace, EventOrTimeout, EventProcessor, EventRecord, ProcessorTrace, Trace,
};
use crate::controller::{FileMode, Session, SessionBuilder};
use crate::error::{E_INVALID_DATA, E_UNEXPECTED, hresult_from_win32};
use crate::test_util::{guid_eq, wait_until_enabled};

const WAIT: Duration = Duration::from_secs(10);
const SHORT: Duration = Duration::from_millis(50);

type TestResult = Result<(), crate::Error>;
type Provider = Pin<Box<tracelogging_dynamic::Provider>>;

fn register_provider(test: &str) -> (Provider, GUID) {
    let provider = Box::pin(tracelogging_dynamic::Provider::new(
        &format!("{test}_test"),
        &tracelogging_dynamic::Provider::options(),
    ));
    unsafe {
        provider.as_ref().register();
    }
    let provider_id = GUID::from_u128(provider.id().to_u128());
    (provider, provider_id)
}

/// Writes one event per keyword, once a session has enabled the provider.
fn write_events(provider: &Provider, keywords: impl IntoIterator<Item = u64>) {
    wait_until_enabled(provider);
    let mut eb = tracelogging_dynamic::EventBuilder::new();
    for keyword in keywords {
        eb.reset("test event", tracelogging::Level::LogAlways, keyword, 0);
        assert_eq!(eb.write(provider, None, None), 0);
    }
}

/// A real-time session with a registered TraceLogging provider enabled.
struct RealtimeSession {
    name: String,
    provider: Provider,
    provider_id: GUID,
    session: Session,
}

impl RealtimeSession {
    fn start(test: &str) -> Result<Self, crate::Error> {
        Self::start_with_keywords(test, 0)
    }

    fn start_with_keywords(test: &str, keywords: u64) -> Result<Self, crate::Error> {
        let name = format!("EtwConsumer-Rust-Tests-{test}");
        let (provider, provider_id) = register_provider(test);
        let session = SessionBuilder::new_realtime_mode(&name)
            .replace_existing()
            .start()?;
        session.enable_provider(&provider_id, 0xFF, keywords)?;
        Ok(RealtimeSession {
            name,
            provider,
            provider_id,
            session,
        })
    }

    fn write(&self, keywords: impl IntoIterator<Item = u64>) {
        write_events(&self.provider, keywords);
    }

    fn is_ours(&self, evt: &EventRecord<'_>) -> bool {
        guid_eq(&evt.provider_id(), &self.provider_id)
    }
}

/// Writes events with keywords `1..=count` to a new log file and returns its name and the
/// events' provider ID.
fn write_events_to_file(test: &str, count: u64) -> Result<(String, GUID), crate::Error> {
    let file_name = crate::test_util::etl_path(&format!("{test}.etl"));
    let (provider, provider_id) = register_provider(test);
    let session = SessionBuilder::new_file_mode(
        &format!("EtwConsumer-Rust-Tests-{test}"),
        &file_name,
        FileMode::Sequential,
    )
    .replace_existing()
    .start()?;
    session.enable_provider(&provider_id, 0xFF, 0)?;
    write_events(&provider, 1..=count);
    session.stop()?; // Flushes and closes the file
    Ok((file_name, provider_id))
}

/// The event's keyword, if it's from our provider rather than the log file's header.
fn our_keyword(evt: &EventRecord<'_>, provider_id: &GUID) -> Option<u64> {
    guid_eq(&evt.provider_id(), provider_id).then(|| evt.keyword())
}

fn not_found() -> crate::Error {
    crate::Error::from_hresult(hresult_from_win32(ERROR_WMI_INSTANCE_NOT_FOUND))
}

// Compile-time check: events can move between threads, and async reads can be spawned.
#[allow(dead_code)]
fn is_send(owned: &'static mut Trace, borrowed: &'static mut BorrowedTrace) {
    fn send<T: Send>(_: T) {}
    fn check<T: Send + Sync>() {}
    check::<EventRecord<'_>>();
    check::<EventOrTimeout<'_>>();
    send(owned.next_async());
    send(borrowed.next_async());
}

#[test]
fn iterate_file() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("IterateFile", 3)?;

    let mut kept = Vec::new();
    for evt in Trace::from_file(&file_name)
        .buffer_count(1)
        .begin_processing()?
    {
        let evt = evt?;
        assert!(evt.is_owned());
        kept.push(evt);
    }
    let keywords = kept.iter().filter_map(|evt| our_keyword(evt, &provider_id));
    assert_eq!(keywords.collect::<Vec<_>>(), [1, 2, 3]);
    Ok(())
}

#[test]
fn iterating_by_reference_keeps_the_trace() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("IterateRef", 3)?;
    let mut trace = Trace::from_file(&file_name).begin_processing()?;
    let first = (&mut trace)
        .into_iter()
        .find_map(|evt| evt.ok().and_then(|evt| our_keyword(&evt, &provider_id)));
    assert_eq!(first, Some(1));

    let mut rest = Vec::new();
    while let Some(evt) = trace.next()? {
        rest.extend(our_keyword(&evt, &provider_id));
    }
    assert_eq!(rest, [2, 3]);
    assert!(trace.next()?.is_none());
    trace.stop_and_wait()
}

#[test]
fn borrowed_file() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("BorrowedFile", 3)?;
    let mut trace = Trace::from_file(&file_name).begin_processing_borrowed()?;
    let mut keywords = Vec::new();
    while let Some(evt) = trace.next()? {
        assert!(evt.is_borrowed());
        keywords.extend(our_keyword(&evt, &provider_id));
    }
    assert_eq!(keywords, [1, 2, 3]);
    trace.stop_and_wait()
}

// Windows APIs must be able to decode an owned event, even after its trace is gone.
#[test]
fn tdh_decodes_owned_events_like_borrowed_ones() -> TestResult {
    fn event_information(evt: &EventRecord<'_>) -> (u32, Vec<u64>) {
        let get = |info: *mut u64, size: &mut u32| unsafe {
            TdhGetEventInformation(evt.as_raw(), 0, std::ptr::null(), info.cast(), size)
        };
        let mut size = 0;
        let err = get(std::ptr::null_mut(), &mut size);
        if err != ERROR_INSUFFICIENT_BUFFER {
            return (err, Vec::new());
        }
        let mut info = vec![0u64; (size as usize).div_ceil(8)];
        (get(info.as_mut_ptr(), &mut size), info)
    }

    let (file_name, provider_id) = write_events_to_file("Tdh", 3)?;
    let mut trace = Trace::from_file(&file_name).begin_processing_borrowed()?;
    let mut events = Vec::new();
    while let Some(evt) = trace.next()? {
        let expected = event_information(&evt);
        let deserialized = EventRecord::from_serialized(&evt.to_serialized())?;
        events.push((evt.into_owned(), deserialized, expected));
    }
    drop(trace);

    let mut decoded = 0;
    for (owned, deserialized, expected) in &events {
        assert_eq!(event_information(owned), *expected);
        assert_eq!(event_information(deserialized), *expected);
        if our_keyword(owned, &provider_id).is_some() {
            assert_eq!(expected.0, 0);
            decoded += 1;
        }
    }
    assert_eq!(decoded, 3);
    Ok(())
}

// Stopping a trace that has already completed must preserve the events still queued.
#[test]
fn stop_after_file_completes_keeps_queued_events() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("StopAfterComplete", 3)?;
    let mut trace = Trace::from_file(&file_name).begin_processing()?;
    assert_eq!(trace.wait_finished(WAIT), Some(Ok(())));
    trace.stop();

    let mut keywords = Vec::new();
    while let Some(evt) = trace.next()? {
        keywords.extend(our_keyword(&evt, &provider_id));
    }
    assert_eq!(keywords, [1, 2, 3]);
    Ok(())
}

// Stopping a log file early isn't an error, and must unblock a callback that's waiting for room in
// the queue or for a lent event to be released.
#[test]
fn stop_file_early() -> TestResult {
    let (file_name, _) = write_events_to_file("StopEarly", 200)?;
    let open = || Trace::from_file(&file_name).buffer_count(1);

    let mut owned = open().begin_processing()?;
    assert!(owned.next()?.is_some());
    owned.stop();
    assert!(owned.next()?.is_none());
    owned.stop_and_wait()?;

    let mut borrowed = open().begin_processing_borrowed()?;
    assert!(borrowed.next()?.is_some());
    borrowed.stop();
    assert!(borrowed.next()?.is_none());
    borrowed.stop_and_wait()?;

    let mut owned = open().begin_processing()?;
    assert!(owned.next()?.is_some());
    owned.stop_and_wait()?;

    let mut borrowed = open().begin_processing_borrowed()?;
    assert!(borrowed.next()?.is_some());
    borrowed.stop_and_wait()
}

// Stopping can close the trace before the background thread has called ProcessTrace.
#[test]
fn stop_session_immediately() -> TestResult {
    let session = RealtimeSession::start("StopImmediately")?;
    for _ in 0..20 {
        Trace::from_session(&session.name)
            .begin_processing()?
            .stop_and_wait()?;
        Trace::from_session(&session.name)
            .begin_processing_borrowed()?
            .stop_and_wait()?;
    }
    Ok(())
}

// A session that doesn't exist only fails once ProcessTrace runs. The error must be returned exactly
// once, so that it can't be missed but loops still end.
#[test]
fn missing_session_is_reported_once() -> TestResult {
    let builder = Trace::from_session("EtwConsumer-Rust-Tests-Missing");

    let items: Vec<_> = builder.clone().begin_processing()?.into_iter().collect();
    assert_eq!(items.len(), 1);
    assert_eq!(*items[0].as_ref().unwrap_err(), not_found());

    let mut owned = builder.clone().begin_processing()?;
    assert_eq!(owned.next().unwrap_err(), not_found());
    assert!(owned.next()?.is_none());
    assert_eq!(owned.stop_and_wait(), Err(not_found()));

    let mut borrowed = builder.begin_processing_borrowed()?;
    assert_eq!(borrowed.next_timeout(WAIT).unwrap_err(), not_found());
    assert!(borrowed.next()?.is_none());
    assert_eq!(borrowed.stop_and_wait(), Err(not_found()));
    Ok(())
}

#[test]
fn connect_realtime_reads_from_the_session() -> TestResult {
    let session = RealtimeSession::start("Connect")?;
    let attached = Session::attach(&session.name)?;
    let mut owned = session.session.connect_realtime().begin_processing()?;
    let mut borrowed = attached.connect_realtime().begin_processing_borrowed()?;
    session.write([1]);
    assert!(session.is_ours(&owned.next()?.expect("the trace is still running")));
    assert!(session.is_ours(&borrowed.next()?.expect("the trace is still running")));

    // The trace ends with the session.
    let stopped = attached.connect_realtime();
    drop(session);
    while owned.next()?.is_some() {}
    while borrowed.next()?.is_some() {}

    // A trace can't be opened once the session has stopped, even if it connected beforehand.
    let err = stopped.begin_processing()?.next().unwrap_err();
    assert_eq!(err, not_found());
    let err = attached.connect_realtime().begin_processing().err();
    assert_eq!(err, Some(not_found()));
    Ok(())
}

// Otherwise, ETW says that the session doesn't exist.
#[test]
fn connect_realtime_requires_a_realtime_session() -> TestResult {
    let not_supported = Some(crate::Error::from_win32(ERROR_NOT_SUPPORTED));
    let name = "EtwConsumer-Rust-Tests-ConnectUnsupported";
    let file_name = crate::test_util::etl_path("ConnectUnsupported.etl");
    let file_mode = || SessionBuilder::new_file_mode(name, &file_name, FileMode::Sequential);

    let session = SessionBuilder::new_buffering_mode(name)
        .replace_existing()
        .start()?;
    let result = session.connect_realtime().begin_processing();
    assert_eq!(result.err(), not_supported);

    let session = file_mode().replace_existing().start()?;
    let result = session.connect_realtime().begin_processing_borrowed();
    assert_eq!(result.err(), not_supported);

    let session = file_mode()
        .realtime_event_delivery()
        .replace_existing()
        .start()?;
    session
        .connect_realtime()
        .begin_processing()?
        .stop_and_wait()
}

#[test]
fn invalid_names_are_rejected() {
    for name in ["", "a\0b"] {
        assert!(Trace::from_file(name).begin_processing().is_err());
        assert!(
            Trace::from_session(name)
                .begin_processing_borrowed()
                .is_err()
        );
    }
}

// A lent event's buffers must stay valid until it's released, however long that takes.
#[test]
fn borrowed_event_stays_valid() -> TestResult {
    let session = RealtimeSession::start("BorrowedValid")?;
    let mut trace = Trace::from_session(&session.name).begin_processing_borrowed()?;
    session.write([1, 2, 3]);

    let evt = trace.next()?.expect("the trace is still running");
    // Give the ETW thread a chance to reuse the event's buffers if the callback returned early.
    std::thread::sleep(Duration::from_millis(200));
    assert!(session.is_ours(&evt));
    assert_eq!(evt.keyword(), 1);
    assert!(evt.system_time().elapsed().unwrap() < WAIT * 6);

    let evt = trace.next()?.expect("the trace is still running");
    assert_eq!(evt.keyword(), 2);

    // A real-time session still delivers buffered events after it's stopped, and then ends.
    trace.stop();
    while trace.next()?.is_some() {}
    trace.stop_and_wait()
}

#[test]
fn next_timeout() -> TestResult {
    fn assert_times_out(evt: Option<EventOrTimeout<'_>>, start: Instant) {
        assert!(matches!(evt, Some(EventOrTimeout::Timeout)), "{evt:?}");
        assert!((SHORT..WAIT).contains(&start.elapsed()));
    }

    let session = RealtimeSession::start("Timeout")?;
    let mut owned = Trace::from_session(&session.name).begin_processing()?;
    let mut borrowed = Trace::from_session(&session.name).begin_processing_borrowed()?;

    let start = Instant::now();
    assert_times_out(owned.next_timeout(SHORT)?, start);
    let start = Instant::now();
    assert_times_out(borrowed.next_timeout(SHORT)?, start);

    // The trace is still running after a timeout, so later events are received. A timeout too long
    // to represent never expires.
    session.write([1]);
    let evt = owned.next_timeout(Duration::MAX)?;
    assert!(matches!(evt, Some(EventOrTimeout::Event(evt)) if session.is_ours(&evt)));
    let evt = borrowed.next_timeout(WAIT)?;
    assert!(matches!(evt, Some(EventOrTimeout::Event(evt)) if session.is_ours(&evt)));
    Ok(())
}

#[test]
fn enable_provider_filters_keywords() -> TestResult {
    let session = RealtimeSession::start_with_keywords("Keywords", 0b110)?;
    let mut trace = Trace::from_session(&session.name).begin_processing()?;
    session.write([0b001, 0b010, 0b1000, 0b100]);
    for expected in [0b010, 0b100] {
        assert_eq!(trace.next()?.unwrap().keyword(), expected);
    }
    Ok(())
}

// A failing processor stops the trace, which ends with the processor's error.
#[test]
fn processor_error_ends_the_trace() -> TestResult {
    struct Failing(mpsc::SyncSender<TestResult>);

    impl EventProcessor for Failing {
        fn on_event(&self, evt: EventRecord<'_>) -> TestResult {
            assert!(evt.is_borrowed());
            Err(crate::Error::from_hresult(E_INVALID_DATA))
        }

        fn complete(&self, result: TestResult) {
            self.0.send(result).unwrap();
        }
    }

    let expected = Err(crate::Error::from_hresult(E_INVALID_DATA));
    let (file_name, _) = write_events_to_file("ProcessorError", 3)?;
    let (tx, rx) = mpsc::sync_channel(1);
    let trace = Trace::from_file(&file_name).begin_processing_with(Failing(tx))?;
    assert_eq!(rx.recv_timeout(WAIT), Ok(expected));
    assert_eq!(trace.stop_and_wait(), expected);

    let session = RealtimeSession::start("ProcessorErrorRealtime")?;
    let (tx, rx) = mpsc::sync_channel(1);
    let trace = Trace::from_session(&session.name).begin_processing_with(Failing(tx))?;
    session.write([1]);
    assert_eq!(rx.recv_timeout(WAIT), Ok(expected));
    assert_eq!(trace.wait(), expected);
    Ok(())
}

struct Counting(GUID, Arc<AtomicUsize>);

impl EventProcessor for Counting {
    fn on_event(&self, evt: EventRecord<'_>) -> TestResult {
        if our_keyword(&evt, &self.0).is_some() {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

// Waiting doesn't stop the trace, and only returns once the processor is gone.
#[test]
fn processor_trace_waits_for_the_end() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("ProcessorWait", 200)?;
    for timeout in [None, Some(WAIT)] {
        let count = Arc::new(AtomicUsize::new(0));
        let processor = Counting(provider_id, count.clone());
        let mut trace = Trace::from_file(&file_name).begin_processing_with(processor)?;
        match timeout {
            Some(timeout) => assert_eq!(trace.wait_timeout(timeout), Some(Ok(()))),
            None => trace.wait()?,
        }
        assert_eq!(count.load(Ordering::Relaxed), 200);
        assert_eq!(Arc::strong_count(&count), 1);
    }

    let missing = Trace::from_session("EtwConsumer-Rust-Tests-MissingProcessor");
    let missing = missing.begin_processing_with(Counting(provider_id, Arc::default()))?;
    assert_eq!(missing.wait(), Err(not_found()));
    Ok(())
}

#[test]
fn processor_trace_wait_timeout_and_stop() -> TestResult {
    let session = RealtimeSession::start("ProcessorTimeout")?;
    let count = Arc::new(AtomicUsize::new(0));
    let processor = Counting(session.provider_id, count.clone());
    let mut trace = Trace::from_session(&session.name).begin_processing_with(processor)?;

    let start = Instant::now();
    assert_eq!(trace.wait_timeout(SHORT), None);
    assert!((SHORT..WAIT).contains(&start.elapsed()));

    trace.stop();
    // The result can be read again.
    assert_eq!(trace.wait_timeout(WAIT), Some(Ok(())));
    assert_eq!(trace.wait_timeout(Duration::ZERO), Some(Ok(())));
    assert_eq!(Arc::strong_count(&count), 1);
    trace.stop_and_wait()
}

// A processor that panics after the trace has ended must be reported, not leave callers waiting.
#[test]
fn processor_panic_is_reported() -> TestResult {
    struct Panicking;

    impl EventProcessor for Panicking {
        fn on_event(&self, _: EventRecord<'_>) -> TestResult {
            Ok(())
        }

        fn complete(&self, _: TestResult) {
            panic!("complete panicked");
        }
    }

    let expected = Err(crate::Error::from_hresult(E_UNEXPECTED));
    let (file_name, _) = write_events_to_file("ProcessorPanic", 1)?;
    let start = || Trace::from_file(&file_name).begin_processing_with(Panicking);
    assert_eq!(start()?.wait(), expected);
    let mut trace: ProcessorTrace = start()?;
    assert_eq!(trace.wait_timeout(WAIT), Some(expected));
    assert_eq!(trace.wait(), expected);
    Ok(())
}

#[tokio::test]
async fn next_async() -> TestResult {
    let (file_name, provider_id) = write_events_to_file("NextAsync", 3)?;

    let mut owned = Trace::from_file(&file_name)
        .buffer_count(0)
        .begin_processing()?;
    let mut keywords = Vec::new();
    while let Some(evt) = owned.next_async().await? {
        keywords.extend(our_keyword(&evt, &provider_id));
    }
    assert_eq!(keywords, [1, 2, 3]);

    let mut borrowed = Trace::from_file(&file_name).begin_processing_borrowed()?;
    let mut keywords = Vec::new();
    while let Some(evt) = borrowed.next_async().await? {
        let copy = EventRecord::from_serialized(&evt.to_serialized())?;
        assert_eq!(copy.user_data(), evt.user_data());
        keywords.extend(our_keyword(&copy, &provider_id));
    }
    assert_eq!(keywords, [1, 2, 3]);

    let missing = Trace::from_session("EtwConsumer-Rust-Tests-MissingAsync");
    let mut missing = missing.begin_processing_borrowed()?;
    assert_eq!(missing.next_async().await.unwrap_err(), not_found());
    assert!(missing.next_async().await?.is_none());
    Ok(())
}

// `next_async` works with the executor's own timeout: giving up on it doesn't lose an event.
#[tokio::test]
async fn next_async_is_cancel_safe() -> TestResult {
    let session = RealtimeSession::start("CancelSafe")?;
    let mut owned = Trace::from_session(&session.name).begin_processing()?;
    let mut borrowed = Trace::from_session(&session.name).begin_processing_borrowed()?;
    assert!(
        tokio::time::timeout(SHORT, owned.next_async())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(SHORT, borrowed.next_async())
            .await
            .is_err()
    );

    session.write([1, 2]);
    for expected in [1, 2] {
        let evt = tokio::time::timeout(WAIT, owned.next_async()).await;
        assert_eq!(evt.unwrap()?.unwrap().keyword(), expected);
        let evt = tokio::time::timeout(WAIT, borrowed.next_async()).await;
        assert_eq!(evt.unwrap()?.unwrap().keyword(), expected);
    }
    Ok(())
}

#[cfg(feature = "futures")]
#[tokio::test]
async fn into_stream() -> TestResult {
    use futures::{StreamExt, TryStreamExt};

    let (file_name, provider_id) = write_events_to_file("IntoStream", 3)?;
    let stream = Trace::from_file(&file_name)
        .buffer_count(1)
        .begin_processing()?
        .into_stream();
    let events: Vec<_> = stream.try_collect().await?;
    let keywords = events
        .iter()
        .filter_map(|evt| our_keyword(evt, &provider_id));
    assert_eq!(keywords.collect::<Vec<_>>(), [1, 2, 3]);

    let missing = Trace::from_session("EtwConsumer-Rust-Tests-MissingStream");
    let items: Vec<_> = missing.begin_processing()?.into_stream().collect().await;
    assert_eq!(items.len(), 1);
    assert_eq!(*items[0].as_ref().unwrap_err(), not_found());
    Ok(())
}
