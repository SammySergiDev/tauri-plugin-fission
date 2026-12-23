//! Storage failures, interrupted launches and the native settings command.
//! Use the actual worker, disk files, and loopback transport for every case.

use super::*;
use crate::{commands, Consent};
use std::path::Path;

const TIMEOUT: Duration = Duration::from_secs(5);

fn opt_in(dir: &Path, server: &Server) -> Fission {
    let settings = Settings {
        api_key: "fis_test".into(),
        endpoint: server.url.clone(),
        app_version: "1.0.0".into(),
        environment: None,
        dir: dir.to_owned(),
        initial_consent: Consent::denied(),
        consent_override: None,
    };
    Fission::start(settings, system_context("1.0.0")).unwrap()
}

fn analytics(value: ConsentValue) -> ConsentPatch {
    ConsentPatch {
        analytics: Some(value),
        ..Default::default()
    }
}

fn assert_inactive(client: &Fission, dir: &Path, server: &Server) {
    let before = server.requests().len();
    assert_eq!(client.consent(), Consent::denied());
    client.track("blocked", None);
    client.identify(Some("blocked".to_owned()), None);
    crash::record(client);
    assert!(client.flush(TIMEOUT));
    assert_eq!(server.requests().len(), before);
    assert!(queued(dir).is_empty());
    assert!(!dir.join("session.json").exists());
}

#[test]
fn a_failed_withdrawal_blocks_the_next_launch_even_without_retry() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path();
    let server = Server::start(vec![ok()]);
    let first = opt_in(dir, &server);
    first.set_consent(analytics(ConsentValue::Granted)).unwrap();
    assert!(first.flush(TIMEOUT));
    assert_eq!(server.events().len(), 1);
    first.track("queued_before_withdrawal", None);

    let blocker = dir.join("consent.json.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(first.set_consent(analytics(ConsentValue::Denied)).is_err());
    assert!(first.consent_pending());
    assert_inactive(&first, dir, &server);
    assert!(first.shutdown(TIMEOUT));
    fs::remove_dir(&blocker).unwrap();

    let second = opt_in(dir, &server);
    assert!(second.consent_pending());
    assert_inactive(&second, dir, &server);
    second.set_consent(analytics(ConsentValue::Denied)).unwrap();
    assert!(!second.consent_pending());
    assert!(second.shutdown(TIMEOUT));

    let third = opt_in(dir, &server);
    assert!(!third.consent_pending());
    assert_inactive(&third, dir, &server);
    assert!(third.shutdown(TIMEOUT));
    assert_eq!(server.events().len(), 1);
}

#[test]
fn a_force_quit_keeps_the_choice_and_reports_the_unclean_exit() {
    for opted_in in [true, false] {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path();
        let server = Server::start(vec![ok()]);
        let launch = |version: &str| match opted_in {
            true => opt_in(dir, &server),
            false => start(dir, &server.url, version),
        };
        let first = launch("1.0.0");
        if opted_in {
            first.set_consent(analytics(ConsentValue::Granted)).unwrap();
        }
        let granted = first.consent();
        first.track("before", None);
        // Simulate a kill. No shutdown, no confirmed panic.
        assert!(!queued(dir).is_empty());
        drop(first);

        let next = launch("1.0.0");
        assert!(!next.consent_pending());
        assert_eq!(next.consent(), granted);
        next.track("after", None);
        assert!(next.shutdown(TIMEOUT));
        let events = server.events();
        assert_eq!(
            events.iter().map(label).collect::<Vec<_>>(),
            [
                event_type::SESSION_START,
                "before",
                event_type::SESSION_END,
                event_type::SESSION_START,
                "after",
                event_type::SESSION_END
            ]
        );
        assert_eq!(
            events[2]["event"]["properties"],
            json!({ "abnormal": true, "reason": "unclean_exit" })
        );
    }
}

#[test]
fn a_failed_withdrawal_survives_a_force_quit_and_restores_no_omitted_permission() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path();
    let server = Server::start(vec![ok()]);
    let first = start(dir, &server.url, "1.0.0");
    first.identify(Some("old".to_owned()), Some(json!({"plan": "old"})));
    first.track("old", None);
    let blocker = dir.join("consent.json.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(first.set_consent(analytics(ConsentValue::Denied)).is_err());
    // The staging path alone also blocks a launch. Without it only the
    // emptied receipt can stop the earlier grant.
    fs::remove_dir(&blocker).unwrap();
    drop(first);

    let next = start(dir, &server.url, "1.0.1");
    assert!(next.consent_pending());
    assert_inactive(&next, dir, &server);
    next.set_consent(analytics(ConsentValue::Granted)).unwrap();
    assert_eq!(next.consent().identify, ConsentValue::Denied);
    assert_eq!(next.consent().diagnostics, ConsentValue::Denied);
    next.identify(Some("blocked".to_owned()), None);
    next.track("new", None);
    assert!(next.shutdown(TIMEOUT));
    assert_eq!(
        server.events().iter().map(label).collect::<Vec<_>>(),
        [event_type::SESSION_START, "new", event_type::SESSION_END]
    );
}

#[test]
fn native_command_reports_a_failed_grant_and_allows_a_settings_retry() {
    let _process = process();
    let (data, id) = app_data();
    let server = Server::start(vec![ok()]);
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().identifier = id;
    let app = mock_builder()
        .plugin(
            Builder::new("fis_test")
                .endpoint(&server.url)
                .require_consent()
                .capture_crashes(false)
                .build(),
        )
        .build(context)
        .unwrap();
    let dir = data.path().join("fission");
    let blocker = dir.join("consent.json.tmp");
    fs::create_dir(&blocker).unwrap();
    let save = || commands::set_consent(app.handle().clone(), analytics(ConsentValue::Granted));
    let error = save().unwrap_err();
    assert!(error.contains("Retry"));
    assert!(!error.contains(dir.to_str().unwrap()));
    assert!(app.fission().consent_pending());
    assert_inactive(app.fission(), &dir, &server);
    assert!(!dir.join("install.json").exists());

    fs::remove_dir(&blocker).unwrap();
    save().unwrap();
    assert!(!app.fission().consent_pending());
    assert!(app.fission().shutdown(TIMEOUT));
    assert_eq!(server.events().len(), 2);
}

#[test]
fn failed_queue_purge_must_succeed_before_a_new_grant() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path();
    let server = Server::start(vec![ok()]);
    let client = start(dir, &server.url, "1.0.0");
    client.identify(Some("withdrawn".to_owned()), None);
    client.track("stale", None);
    let path = dir.join("queue.jsonl");
    let stale = dir.join("queue.backup");
    fs::rename(&path, &stale).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(client.set_consent(analytics(ConsentValue::Denied)).is_err());
    assert!(client
        .set_consent(analytics(ConsentValue::Granted))
        .is_err());
    assert!(client.consent_pending());
    assert!(client.flush(TIMEOUT));
    assert!(server.requests().is_empty());
    fs::remove_dir(&path).unwrap();
    fs::rename(stale, &path).unwrap();
    client
        .set_consent(analytics(ConsentValue::Granted))
        .unwrap();
    client.track("new", None);
    assert!(client.shutdown(TIMEOUT));
    let next = opt_in(dir, &server);
    assert!(next.shutdown(TIMEOUT));
    let sent = serde_json::to_string(&server.events()).unwrap();
    assert!(!sent.contains("stale"));
    assert!(!sent.contains("withdrawn"));
}

#[test]
fn startup_override_limits_the_saved_choice_before_queue_replay() {
    let _process = process();
    let (data, id) = app_data();
    let dir = data.path().join("fission");
    let offline = Server::start(vec![(500, vec![], "{}".into())]);
    let first = opt_in(&dir, &offline);
    first.set_consent(analytics(ConsentValue::Granted)).unwrap();
    first.track("offline", None);
    assert!(!first.shutdown(TIMEOUT));
    assert!(!queued(&dir).is_empty());

    let server = Server::start(vec![ok()]);
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().identifier = id;
    let app = mock_builder()
        .plugin(
            Builder::new("fis_test")
                .endpoint(&server.url)
                .require_consent()
                .consent_override(Consent::denied())
                .capture_crashes(false)
                .build(),
        )
        .build(context)
        .unwrap();
    assert_inactive(app.fission(), &dir, &server);
    assert!(app.fission().shutdown(TIMEOUT));
    drop(app);
    let next = start(&dir, &server.url, "1.0.1");
    assert_inactive(&next, &dir, &server);
    assert!(next.shutdown(TIMEOUT));
    assert!(server.events().is_empty());
}

#[test]
fn an_implicit_default_never_becomes_an_explicit_grant() {
    let data = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let first = start(data.path(), &server.url, "1.0.0");
    first
        .set_consent(ConsentPatch {
            identify: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    assert!(first.shutdown(TIMEOUT));
    let second = opt_in(data.path(), &server);
    assert_inactive(&second, data.path(), &server);
    assert!(second.shutdown(TIMEOUT));
}

#[cfg(unix)]
#[test]
fn a_read_only_directory_during_withdrawal_cannot_revive_a_grant() {
    use std::os::unix::fs::PermissionsExt;

    let data = tempfile::tempdir().unwrap();
    let dir = data.path();
    let server = Server::start(vec![ok()]);
    let first = opt_in(dir, &server);
    first.set_consent(analytics(ConsentValue::Granted)).unwrap();
    first.track("stale", None);
    let perms = fs::metadata(dir).unwrap().permissions();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
    // A privileged test process may ignore directory permissions. Keep a
    // deterministic storage fault in that environment too.
    let blocker = dir.join("consent.json.tmp");
    let blocked_with_directory = fs::create_dir(&blocker).is_ok();
    let saved = first.set_consent(analytics(ConsentValue::Denied));
    let drained = first.shutdown(TIMEOUT);
    fs::set_permissions(dir, perms).unwrap();
    if blocked_with_directory {
        fs::remove_dir(blocker).unwrap();
    }
    assert!(saved.is_err());
    assert!(drained);
    assert!(server.requests().is_empty());
    let next = opt_in(dir, &server);
    assert!(next.consent_pending());
    assert_inactive(&next, dir, &server);
    assert!(next.shutdown(TIMEOUT));
    assert!(server.requests().is_empty());
}

#[test]
fn missing_storage_and_broken_session_marker_keep_host_usable() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("fission");
    let server = Server::start(vec![ok()]);
    fs::write(&dir, b"occupied").unwrap();
    let first = start(&dir, &server.url, "1.0.0");
    assert!(first.consent_pending());
    assert_inactive(&first, &dir, &server);
    fs::remove_file(&dir).unwrap();
    first.set_consent(analytics(ConsentValue::Granted)).unwrap();
    assert!(first.shutdown(TIMEOUT));
    let blocker = dir.join("session.json.tmp");
    fs::create_dir(&blocker).unwrap();
    let second = opt_in(&dir, &server);
    assert!(second.consent_pending());
    assert_inactive(&second, &dir, &server);
    fs::remove_dir(blocker).unwrap();
    second.set_consent(analytics(ConsentValue::Denied)).unwrap();
    assert!(second.shutdown(TIMEOUT));
}

#[test]
fn legacy_and_torn_receipts_cannot_admit_a_backlog() {
    for interrupted in [false, true] {
        let data = tempfile::tempdir().unwrap();
        let dir = data.path();
        let server = Server::start(vec![ok()]);
        let first = start(dir, &server.url, "1.0.0");
        first.track("old", None);
        let receipt = dir.join("consent.json");
        if interrupted {
            Consent::default().save(&receipt).unwrap();
            fs::write(dir.join("consent.json.tmp"), b"{").unwrap();
        } else {
            fs::write(receipt, serde_json::to_vec(&Consent::default()).unwrap()).unwrap();
        }
        let next = opt_in(dir, &server);
        assert!(next.consent_pending());
        assert_inactive(&next, dir, &server);
        assert!(next.shutdown(TIMEOUT));
        assert!(server.requests().is_empty());
    }
}

#[test]
fn identity_withdrawal_blocks_group_stamps_and_direct_identity_events() {
    let data = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let first = start(data.path(), &server.url, "1.0.0");
    first.track("group", Some(json!({"id":"old"})));
    first.track("stamped", Some(json!({"groupId":"old"})));
    first
        .set_consent(ConsentPatch {
            identify: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    first.track("group", Some(json!({"id":"new"})));
    first.track("identify", Some(json!({"userId":"new"})));
    first.track("allowed", Some(json!({"groupId":"new","groupTraits":{"plan":"new"},"identifiedUserId":"new","userTraits":{"team":"new"},"rows":3})));
    assert!(first.shutdown(TIMEOUT));
    let events = server.events();
    assert_eq!(
        events.iter().map(label).collect::<Vec<_>>(),
        [
            event_type::SESSION_START,
            "allowed",
            event_type::SESSION_END
        ]
    );
    assert_eq!(events[1]["event"]["properties"], json!({"rows":3}));
}

#[test]
fn the_first_failed_grant_keeps_its_retry_prompt_if_storage_recovers_before_exit() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path();
    let server = Server::start(vec![ok()]);
    let first = opt_in(dir, &server);
    let blocker = dir.join("consent.json.tmp");
    fs::create_dir(&blocker).unwrap();
    assert!(first.set_consent(analytics(ConsentValue::Granted)).is_err());
    fs::remove_dir(&blocker).unwrap();
    assert!(first.shutdown(TIMEOUT));
    let next = opt_in(dir, &server);
    assert!(next.consent_pending());
    assert_inactive(&next, dir, &server);
    assert!(!dir.join("install.json").exists());
    assert!(next.shutdown(TIMEOUT));
}
