use etw_helpers::controller::{SessionBuilder, get_existing_session};
use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_WMI_INSTANCE_NOT_FOUND};

fn is_running(session_name: &str) -> bool {
    match get_existing_session(session_name) {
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

// Only a handle to a session you started stops it when dropped.
#[test]
fn dropping_an_attached_or_detached_handle_leaves_the_session_running()
-> Result<(), etw_helpers::Error> {
    const NAME: &str = "EtwSession-Rust-Tests-Detach";

    let session = SessionBuilder::new_realtime_mode(NAME)
        .replace_existing()
        .start()?;
    drop(get_existing_session(NAME)?);
    assert!(is_running(NAME));

    drop(session.detach());
    assert!(is_running(NAME));

    let stats = get_existing_session(NAME)?.stop()?;
    assert_eq!(stats.events_lost, 0);
    assert!(!is_running(NAME));
    Ok(())
}
