use etw_helpers::controller::{Session, SessionBuilder};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_WMI_INSTANCE_NOT_FOUND};

fn is_running(session_name: &str) -> bool {
    match Session::attach(session_name) {
        Ok(_) => true,
        Err(err) => {
            let not_found = etw_helpers::Error::from_win32(ERROR_WMI_INSTANCE_NOT_FOUND);
            assert_eq!(err, not_found);
            false
        }
    }
}

#[test]
fn starting_replaces_an_existing_session_only_if_asked() -> Result<(), etw_helpers::Error> {
    const NAME: &str = "EtwSession-Rust-Tests-Replace";

    let _first = SessionBuilder::new_buffering_mode(NAME)
        .replace_existing()
        .start()?
        .detach();
    let err = SessionBuilder::new_buffering_mode(NAME).start().err();
    assert_eq!(
        err,
        Some(etw_helpers::Error::from_win32(ERROR_ALREADY_EXISTS))
    );

    let second = SessionBuilder::new_realtime_mode(NAME)
        .replace_existing()
        .start()?;
    assert_eq!(second.statistics()?.events_lost, 0);
    drop(second);
    assert!(!is_running(NAME));
    Ok(())
}

// Only a session you started stops when dropped.
#[test]
fn dropping_an_attached_or_detached_session_leaves_it_running() -> Result<(), etw_helpers::Error> {
    const NAME: &str = "EtwSession-Rust-Tests-Detach";

    let session = SessionBuilder::new_realtime_mode(NAME)
        .replace_existing()
        .start()?;
    drop(Session::attach(NAME)?);
    assert!(is_running(NAME));

    drop(session.detach());
    assert!(is_running(NAME));

    let stats = Session::attach(NAME)?.stop()?;
    assert_eq!(stats.events_lost, 0);
    assert!(!is_running(NAME));
    Ok(())
}

// ETW reuses a stopped session's handle, usually for the next session to start.
#[test]
fn stale_session_does_not_affect_other_sessions() -> Result<(), etw_helpers::Error> {
    const STALE: &str = "EtwSession-Rust-Tests-Stale";
    const OTHER: &str = "EtwSession-Rust-Tests-Other";
    let not_found = Some(etw_helpers::Error::from_win32(ERROR_WMI_INSTANCE_NOT_FOUND));
    let start = |name| {
        SessionBuilder::new_realtime_mode(name)
            .replace_existing()
            .start()
    };

    // Assigning drops the old session after the new one, with the same name, has started.
    let mut session = start(STALE)?;
    for _ in 0..3 {
        session = start(STALE)?;
        session.statistics()?;
    }

    Session::attach(STALE)?.stop()?;
    let other = start(OTHER)?;
    let provider = windows_sys::core::GUID::from_u128(0x7e8f0fd3_9a0c_4a53_8a6f_6a7f5d0f3a11);
    assert_eq!(session.statistics().err(), not_found);
    assert_eq!(session.enable_provider(&provider, 0xFF, 0).err(), not_found);
    assert_eq!(session.disable_provider(&provider).err(), not_found);
    assert_eq!(
        session.connect_realtime().begin_processing().err(),
        not_found
    );
    drop(session);
    other.statistics()?;
    Ok(())
}
