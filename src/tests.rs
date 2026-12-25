//! The client, the crash path and the plugin on Tauri's mock runtime, each
//! against the local ingest double.

#[path = "consent_recovery.rs"]
mod consent_recovery;

use std::{
    fs,
    sync::{Mutex, MutexGuard},
    thread,
    time::Duration,
};

use serde_json::{json, Value};
use tauri::{test::mock_builder, Manager, WebviewWindowBuilder};

use crate::{
    check::check_envelope_json,
    client::{Fission, Settings},
    consent::ConsentPatch,
    contract::{event, event_type},
    crash,
    lifecycle::system_context,
    test_support::{label, ok, Server},
    Builder, ConsentValue, FissionExt,
};

/// The panic hook is process-wide. Serialize it with the mock runtimes.
static PROCESS: Mutex<()> = Mutex::new(());

fn process() -> MutexGuard<'static, ()> {
    PROCESS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Use the same folder resolver as the plugin on every OS. A random bundle
/// identifier isolates concurrent tests and lets the opt-in test reopen its
/// own data without changing the process environment.
fn app_data() -> (tempfile::TempDir, String) {
    let root = tauri::test::mock_app().path().data_dir().unwrap();
    fs::create_dir_all(&root).unwrap();
    let data = tempfile::Builder::new()
        .prefix("gg.fission.test-")
        .tempdir_in(root)
        .unwrap();
    let id = data.path().file_name().unwrap().to_str().unwrap().into();
    (data, id)
}

fn start(dir: &std::path::Path, endpoint: &str, app_version: &str) -> Fission {
    let settings = Settings {
        api_key: "fis_test".into(),
        endpoint: endpoint.into(),
        app_version: app_version.into(),
        environment: None,
        dir: dir.to_owned(),
        initial_consent: crate::Consent::default(),
        consent_override: None,
    };
    Fission::start(settings, system_context(app_version)).unwrap()
}

fn queued(dir: &std::path::Path) -> Vec<Value> {
    fs::read_to_string(dir.join("queue.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn a_session_sends_start_events_and_identity_and_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.4.0");
    client.track("export_finished", Some(json!({ "rows": 12 })));
    client.identify(Some("user-7".into()), Some(json!({ "plan": "pro" })));
    client.track("after_identify", None);
    assert!(client.flush(Duration::from_secs(5)));

    let events = server.events();
    let labels: Vec<&str> = events.iter().map(label).collect();
    assert_eq!(
        labels,
        [
            event_type::SESSION_START,
            "export_finished",
            event::IDENTIFY,
            "after_identify"
        ]
    );
    let first = &events[0];
    assert_eq!(first["appVersion"], "1.4.0");
    assert_eq!(first["sessionId"], client.session_id());
    let props = &first["event"]["properties"];
    assert_eq!(props["system"]["appVersion"], "1.4.0");
    assert_eq!(props["sdk"]["kind"], "tauri");
    assert_eq!(
        props["consent"],
        json!({ "analytics": "granted", "identify": "granted", "diagnostics": "granted" })
    );
    assert_eq!(events[1]["event"]["properties"], json!({ "rows": 12 }));
    let identify = &events[2]["event"]["properties"];
    assert_eq!(identify["userId"], "user-7");
    assert_eq!(identify["previousAnonymousId"], events[0]["userId"]);
    assert_eq!(
        events[3]["event"]["properties"],
        json!({ "identifiedUserId": "user-7", "userTraits": { "plan": "pro" } })
    );
    assert!(queued(dir.path()).is_empty(), "sent events leave the file");

    // Same install id on the next launch. A run that ends without an exit
    // is covered in consent_recovery.
    assert!(client.shutdown(Duration::from_secs(5)));
    let next = start(dir.path(), &server.url, "1.4.1");
    assert!(next.flush(Duration::from_secs(5)));
    let events = server.events();
    let end = &events[4];
    assert_eq!(label(end), event_type::SESSION_END);
    assert_eq!(end["sessionId"], client.session_id());
    assert_eq!(end["appVersion"], "1.4.0");
    assert!(end["event"]["properties"]["abnormal"].is_null());
    assert_eq!(events[5]["userId"], events[0]["userId"]);
    assert_ne!(events[5]["sessionId"], events[0]["sessionId"]);
}

#[test]
fn consent_gates_events_and_persists() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    let denied = |f: fn(&mut ConsentPatch)| {
        let mut patch = ConsentPatch::default();
        f(&mut patch);
        client.set_consent(patch).unwrap();
    };
    denied(|p| p.identify = Some(ConsentValue::Denied));
    client.identify(Some("user-7".into()), None);
    client.track("still_sent", None);
    assert!(client.flush(Duration::from_secs(5)));
    denied(|p| p.analytics = Some(ConsentValue::Denied));
    client.track("dropped", None);
    assert!(client.flush(Duration::from_secs(5)));
    let labels: Vec<String> = server
        .events()
        .iter()
        .map(|e| label(e).to_owned())
        .collect();
    assert_eq!(labels, [event_type::SESSION_START, "still_sent"]);
    assert_eq!(client.consent().analytics, ConsentValue::Denied);
    assert_eq!(client.consent().identify, ConsentValue::Denied);

    // Denied is remembered: the next launch sends nothing at all.
    let next = start(dir.path(), &server.url, "1.0.0");
    assert!(next.flush(Duration::from_secs(5)));
    assert_eq!(server.events().len(), 2);
}

#[test]
fn analytics_denial_drops_buffered_events_and_prevents_replay() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    client.track("pending", None);
    client
        .set_consent(ConsentPatch {
            analytics: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    client.identify(Some("no-id".into()), Some(json!({"account":"no-traits"})));
    client.track("after", None);
    assert!(queued(dir.path()).is_empty());
    assert!(client.flush(Duration::from_secs(5)));
    assert!(server.events().is_empty());
    assert!(client.shutdown(Duration::from_secs(5)));
    let next = start(dir.path(), &server.url, "1.0.1");
    assert!(next.shutdown(Duration::from_secs(5)));
    assert!(server.events().is_empty());
}

#[test]
fn a_denial_on_disk_wins_over_a_stale_offline_queue() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    client.track("stale", None);
    let backlog = fs::read(dir.path().join("queue.jsonl")).unwrap();
    client
        .set_consent(ConsentPatch {
            analytics: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    // Simulate the previous process exiting after saving the choice but
    // before it could rewrite the queue.
    fs::write(dir.path().join("queue.jsonl"), backlog).unwrap();
    let next = start(dir.path(), &server.url, "1.0.1");
    assert!(next.shutdown(Duration::from_secs(5)));
    assert!(server.events().is_empty());
    assert!(queued(dir.path()).is_empty());
}

#[test]
fn withdrawing_identity_forgets_traits_and_preserves_anonymous_activity() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    client.track("anonymous", None);
    client.identify(
        Some("member-42".into()),
        Some(json!({"account": "forget-me"})),
    );
    client.track("with_traits", None);
    client
        .set_consent(ConsentPatch {
            identify: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    client.track("after", None);
    client.identify(Some("refused".into()), None);
    client
        .set_consent(ConsentPatch {
            identify: Some(ConsentValue::Granted),
            ..Default::default()
        })
        .unwrap();
    client.track("regranted", None);
    assert!(client.shutdown(Duration::from_secs(5)));
    let events = server.events();
    let body = serde_json::to_string(&events).unwrap();
    for value in [
        "member-42",
        "forget-me",
        "refused",
        "userTraits",
        "identifiedUserId",
    ] {
        assert!(!body.contains(value), "retained {value}");
    }
    for name in ["anonymous", "after", "regranted"] {
        assert!(events.iter().any(|e| label(e) == name), "missing {name}");
    }
    assert!(!events.iter().any(|e| label(e) == event::IDENTIFY));
}

#[test]
fn an_envelope_ingest_would_refuse_is_dropped_alone() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    client.track(&"n".repeat(crate::contract::MAX_NAME_LENGTH + 1), None);
    client.track("fine", Some(json!("not an object")));
    client.track("kept", None);
    assert!(client.flush(Duration::from_secs(5)));
    let labels: Vec<String> = server
        .events()
        .iter()
        .map(|e| label(e).to_owned())
        .collect();
    assert_eq!(labels, [event_type::SESSION_START, "kept"]);
}

#[test]
fn a_401_holds_the_queue_and_a_500_keeps_it_for_later() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![(401, vec![], "{}".into())]);
    let client = start(dir.path(), &server.url, "1.0.0");
    assert!(!client.flush(Duration::from_secs(5)));
    assert!(!client.flush(Duration::from_secs(5)));
    assert_eq!(
        server.requests().len(),
        1,
        "no request after an auth refusal"
    );
    assert_eq!(queued(dir.path()).len(), 1);

    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![(500, vec![], "".into()), ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    assert!(!client.flush(Duration::from_secs(5)));
    assert_eq!(queued(dir.path()).len(), 1);
    assert!(
        client.flush(Duration::from_secs(5)),
        "an explicit flush retries now"
    );
    assert!(queued(dir.path()).is_empty());
}

#[test]
fn offline_flush_and_shutdown_retry_a_failed_queue_write() {
    for shutdown in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let offline = Server::start(vec![(503, vec![], "{}".into())]);
        let client = start(dir.path(), &offline.url, "1.0.0");
        let queue = dir.path().join(crate::queue::QUEUE_FILE);
        let backup = dir.path().join("queue-backup");
        fs::rename(&queue, &backup).unwrap();
        fs::create_dir(&queue).unwrap();
        client.track("after_disk_failure", None);
        fs::remove_dir(&queue).unwrap();
        fs::rename(&backup, &queue).unwrap();
        assert_eq!(queued(dir.path()).len(), 1);

        let timeout = Duration::from_secs(5);
        let drained = if shutdown {
            client.shutdown(timeout)
        } else {
            client.flush(timeout)
        };
        assert!(!drained);
        let rows = queued(dir.path());
        let mut expected = vec![event_type::SESSION_START, "after_disk_failure"];
        if shutdown {
            expected.push(event_type::SESSION_END);
        }
        assert_eq!(rows.iter().map(label).collect::<Vec<_>>(), expected);
        if !shutdown {
            assert!(!client.shutdown(timeout));
        }

        let online = Server::start(vec![ok()]);
        let reopened = start(dir.path(), &online.url, "1.0.0");
        assert!(reopened.flush(timeout));
        assert_eq!(
            online
                .events()
                .iter()
                .filter(|row| label(row) == "after_disk_failure")
                .count(),
            1
        );
    }
}

/// Runs in a child process so the test can read its real stderr.
#[test]
fn a_rejected_key_is_visible_in_development_without_a_logger() {
    const CHILD: &str = "FISSION_TEST_REJECTED_KEY";
    if std::env::var_os(CHILD).is_some() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::start(vec![(401, vec![], "{}".into())]);
        let client = start(dir.path(), &server.url, "1.0.0");
        assert!(!client.flush(Duration::from_secs(5)));
        assert!(!client.flush(Duration::from_secs(5)));
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::a_rejected_key_is_visible_in_development_without_a_logger",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines = stderr.matches("the SDK key was rejected (401)").count();
    assert_eq!(lines, usize::from(cfg!(debug_assertions)), "{stderr}");
    assert!(!stderr.contains("fis_test"));
}

#[test]
fn a_402_holds_the_queue_even_for_an_explicit_flush() {
    let dir = tempfile::tempdir().unwrap();
    let quota = (
        "x-fission-quota",
        "level=over; resets=2099-01-01".to_owned(),
    );
    let server = Server::start(vec![(
        402,
        vec![quota],
        r#"{"error":"quota_exceeded"}"#.into(),
    )]);
    let client = start(dir.path(), &server.url, "1.0.0");
    assert!(!client.flush(Duration::from_secs(5)));
    assert!(!client.flush(Duration::from_secs(5)));
    assert_eq!(server.requests().len(), 1, "no request while paused");
    assert_eq!(queued(dir.path()).len(), 1, "nothing dropped");
}

fn crashes(dir: &std::path::Path) -> Vec<Value> {
    queued(dir)
        .into_iter()
        .filter(|e| label(e) == event::APP_CRASH)
        .collect()
}

fn crashed(dir: &std::path::Path) -> bool {
    crash::SessionMarker::read(dir).unwrap().crashed
}

#[test]
fn a_panic_on_main_writes_one_app_crash_and_the_next_launch_sends_it() {
    let _process = process();
    let dir = tempfile::tempdir().unwrap();
    let client = start(dir.path(), "http://127.0.0.1:9", "2.0.0");
    crash::install_panic_hook(&client);
    // A panic on another thread ends only that thread: no crash.
    let survived = thread::spawn(|| panic!("worker")).join();
    assert!(!crashed(dir.path()));
    assert!(crashes(dir.path()).is_empty());
    // The hook calls a panic on the thread named `main` fatal; a run ends at
    // its first crash, so a second one records nothing more.
    for message in ["boom", "again"] {
        let died = thread::Builder::new()
            .name("main".into())
            .spawn(move || panic!("{message}"))
            .unwrap()
            .join();
        assert!(died.is_err());
    }
    let _ = std::panic::take_hook();
    assert!(survived.is_err());
    assert!(crashed(dir.path()));

    // On disk before the process could die, with only the contract's
    // properties: no message, no stack.
    let written = crashes(dir.path());
    assert_eq!(written.len(), 1, "exactly one app.crash");
    let crash = &written[0];
    assert!(
        check_envelope_json(&crash.to_string()).is_none(),
        "a valid envelope"
    );
    assert_eq!(crash["event"]["type"], event_type::CUSTOM);
    assert_eq!(crash["sessionId"], client.session_id());
    assert_eq!(crash["appVersion"], "2.0.0");
    assert_eq!(
        crash["event"]["properties"],
        json!({
            "process_type": "main",
            "reason": "panic",
            "fatal": true,
            "os": crate::lifecycle::node_platform(std::env::consts::OS),
        })
    );
    assert!(!crash.to_string().contains("boom"), "no message");

    let server = Server::start(vec![ok()]);
    let next = start(dir.path(), &server.url, "2.0.1");
    assert!(next.flush(Duration::from_secs(5)));
    let events = server.events();
    let labels: Vec<&str> = events.iter().map(label).collect();
    assert_eq!(
        labels,
        [
            event_type::SESSION_START,
            event::APP_CRASH,
            event_type::SESSION_END,
            event_type::SESSION_START
        ]
    );
    // Sent as written: the crashed run's id, session, version and time.
    assert_eq!(&events[1], crash);
    let end = &events[2];
    assert_eq!(end["sessionId"], client.session_id());
    assert_eq!(end["appVersion"], "2.0.0");
    assert_eq!(
        end["event"]["properties"],
        json!({ "abnormal": true, "reason": "crash" })
    );
}

#[test]
fn a_crash_without_analytics_consent_leaves_no_marker_or_event() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(dir.path(), "http://127.0.0.1:9", "1.0.0");
    client
        .set_consent(ConsentPatch {
            analytics: Some(ConsentValue::Denied),
            ..Default::default()
        })
        .unwrap();
    crash::record(&client);
    assert!(!dir.path().join("session.json").exists());
    assert!(crashes(dir.path()).is_empty());
}

#[test]
fn a_crash_while_the_queue_is_locked_goes_straight_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(dir.path(), "http://127.0.0.1:9", "1.0.0");
    // As when the panicking thread itself holds the queue.
    let held = client.inner.queue.lock().unwrap();
    crash::record(&client);
    drop(held);
    assert_eq!(crashes(dir.path()).len(), 1);
}

#[test]
fn require_consent_waits_for_a_choice_before_the_first_session() {
    let _process = process();
    let (data, id) = app_data();
    let server = Server::start(vec![ok(), ok()]);
    let build = || {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.config_mut().identifier = id.clone();
        mock_builder()
            .plugin(
                Builder::new("fis_test")
                    .endpoint(&server.url)
                    .require_consent()
                    .capture_crashes(false)
                    .build(),
            )
            .build(context)
            .unwrap()
    };
    let app = build();
    let client = app.fission();
    assert_eq!(app.path().app_data_dir().unwrap(), data.path());
    let dir = data.path().join("fission");
    assert_eq!(client.consent(), crate::Consent::denied());
    client.track("before_choice", None);
    client.identify(Some("no".into()), None);
    assert!(client.flush(Duration::from_secs(5)));
    assert!(server.events().is_empty());
    assert!(!dir.join("session.json").exists());
    assert!(!dir.join("install.json").exists());
    let allow = ConsentPatch {
        analytics: Some(ConsentValue::Granted),
        ..Default::default()
    };
    client.set_consent(allow).unwrap();
    client.set_consent(allow).unwrap();
    assert!(dir.join("session.json").exists());
    client.identify(Some("no".into()), None);
    client.track("granted", None);
    assert!(client.shutdown(Duration::from_secs(5)));
    let first = server.events();
    let names: Vec<_> = first.iter().map(label).collect();
    assert_eq!(
        names,
        [
            event_type::SESSION_START,
            "granted",
            event_type::SESSION_END
        ]
    );
    assert_eq!(
        first[0]["event"]["properties"]["consent"]["identify"],
        "denied"
    );
    drop(app);

    let second = build();
    assert_eq!(second.fission().consent().analytics, ConsentValue::Granted);
    assert_eq!(second.fission().consent().identify, ConsentValue::Denied);
    assert!(second.fission().shutdown(Duration::from_secs(5)));
    assert_eq!(server.events().len(), 5);
}

#[test]
fn the_plugin_records_the_app_and_its_windows_on_the_mock_runtime() {
    let _process = process();
    let (data, id) = app_data();
    let server = Server::start(vec![ok()]);
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().identifier = id;
    let app = mock_builder()
        .plugin(
            Builder::new("fis_test")
                .endpoint(&server.url)
                .capture_crashes(false)
                .build(),
        )
        .build(context)
        .unwrap();
    assert_eq!(app.path().app_data_dir().unwrap(), data.path());
    let dir = data.path().join("fission");

    let window = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let handle = app.handle().clone();
    crate::commands::track(
        handle.clone(),
        "clicked".into(),
        Some(json!({ "button": "export" })),
    );
    crate::commands::identify(handle.clone(), Some("user-9".into()), None);
    crate::commands::set_consent(
        handle.clone(),
        ConsentPatch {
            diagnostics: Some(ConsentValue::Denied),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        crate::commands::session_id(handle.clone()).as_deref(),
        Some(app.fission().session_id())
    );
    assert!(crate::commands::flush(handle.clone()));
    assert!(fs::read_to_string(dir.join("consent.json"))
        .unwrap()
        .contains(r#""diagnostics":"denied""#));

    thread::spawn(move || {
        thread::sleep(Duration::from_millis(300));
        window.close().unwrap();
    });
    app.run(|_, _| {});

    let events = server.wait_for(|e| e.iter().any(|e| label(e) == event_type::SESSION_END));
    for event in &events {
        assert_eq!(
            event["event"]["properties"].get("env"),
            (cfg!(debug_assertions) && tauri::is_dev()).then_some(&json!("development"))
        );
    }
    let labels: Vec<&str> = events.iter().map(label).collect();
    for expected in [
        event_type::SESSION_START,
        event::TAURI_WINDOW_CREATED,
        "clicked",
        event::IDENTIFY,
        event::TAURI_APP_READY,
        event::TAURI_APP_EXIT,
        event_type::SESSION_END,
    ] {
        assert!(
            labels.contains(&expected),
            "{expected} missing from {labels:?}"
        );
    }
    let end = events
        .iter()
        .find(|e| label(e) == event_type::SESSION_END)
        .unwrap();
    assert!(end["event"]["durationMs"].as_u64().is_some());
    assert!(end["event"]["properties"].get("abnormal").is_none());
    let created = events
        .iter()
        .find(|e| label(e) == event::TAURI_WINDOW_CREATED)
        .unwrap();
    assert_eq!(created["event"]["properties"]["label"], "main");
    assert!(
        !dir.join("session.json").exists(),
        "a clean exit leaves no open session"
    );
}

#[test]
fn a_build_override_applies_to_every_event_including_a_recovered_crash() {
    let _process = process();
    let (data, id) = app_data();
    let mut context = tauri::test::mock_context(tauri::test::noop_assets());
    context.config_mut().identifier = id;
    let app = mock_builder()
        .plugin(
            Builder::new("fis_test")
                .endpoint("http://127.0.0.1:9")
                .environment("qa")
                .capture_crashes(false)
                .build(),
        )
        .build(context)
        .unwrap();
    let client = app.fission();
    client.track("export.started", None);
    client.track(
        "export.completed",
        Some(json!({"env": "production", "environment": "user choice"})),
    );
    client.track("custom.null", Some(json!({"env": null})));
    client.track("custom.empty", Some(json!({"env": ""})));
    crash::record(client);
    drop(app);

    let server = Server::start(vec![ok()]);
    let next = start(&data.path().join("fission"), &server.url, "2.0.0");
    assert!(next.flush(Duration::from_secs(5)));
    let events = server.events();
    assert_eq!(
        events.iter().map(label).collect::<Vec<_>>(),
        [
            event_type::SESSION_START,
            "export.started",
            "export.completed",
            "custom.null",
            "custom.empty",
            event::APP_CRASH,
            event_type::SESSION_END,
            event_type::SESSION_START,
        ]
    );
    for event in [&events[0], &events[1], &events[5], &events[6]] {
        assert_eq!(event["event"]["properties"]["env"], "qa");
    }
    assert_eq!(events[2]["event"]["properties"]["env"], "production");
    assert_eq!(
        events[2]["event"]["properties"]["environment"],
        "user choice"
    );
    assert_eq!(
        events[3]["event"]["properties"].get("env"),
        Some(&Value::Null)
    );
    assert_eq!(events[4]["event"]["properties"]["env"], "");
    assert!(events[7]["event"]["properties"].get("env").is_none());
}

#[test]
fn window_focus_is_recorded_by_default_and_can_be_turned_off() {
    assert!(Builder::new("fis_test").track_focus, "on by default");
    assert!(!Builder::new("fis_test").track_focus(false).track_focus);

    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    use crate::lifecycle::on_window_event;
    use tauri::WindowEvent;
    on_window_event(&client, "main", &WindowEvent::Focused(true), true);
    on_window_event(&client, "main", &WindowEvent::Focused(false), true);
    on_window_event(&client, "main", &WindowEvent::Focused(true), false);
    on_window_event(&client, "prefs", &WindowEvent::Destroyed, false);
    on_window_event(
        &client,
        "main",
        &WindowEvent::Moved(Default::default()),
        true,
    );
    assert!(client.flush(Duration::from_secs(5)));
    let got: Vec<(String, Value)> = server.events()[1..]
        .iter()
        .map(|e| {
            (
                label(e).to_owned(),
                e["event"]["properties"]["label"].clone(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (event::TAURI_WINDOW_FOCUSED.to_owned(), json!("main")),
            (event::TAURI_WINDOW_BLURRED.to_owned(), json!("main")),
            (event::TAURI_WINDOW_DESTROYED.to_owned(), json!("prefs")),
        ]
    );
}

/// `wire/emitted.jsonl`: one sample of every catalog event the plugin emits,
/// `{ name, properties }`, which the `@fissiongg/sdk` tests check against each
/// entry's properties. Rewrite it with
/// `FISSION_BLESS=1 cargo test`.
#[test]
fn every_event_the_plugin_emits_matches_the_committed_sample() {
    use tauri::{RunEvent, WindowEvent};

    use crate::lifecycle::{on_run_event, on_window_event, window_created};

    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(vec![ok()]);
    let client = start(dir.path(), &server.url, "1.0.0");
    on_run_event(&client, &RunEvent::Ready, true);
    on_run_event(&client, &RunEvent::Resumed, true);
    window_created(&client, "main");
    on_window_event(&client, "main", &WindowEvent::Focused(true), true);
    on_window_event(&client, "main", &WindowEvent::Focused(false), true);
    on_window_event(&client, "main", &WindowEvent::Destroyed, true);
    client.identify(Some("user-1".into()), Some(json!({ "plan": "pro" })));
    on_run_event(&client, &RunEvent::Exit, true);
    let mut events = server.wait_for(|e| e.iter().any(|e| label(e) == event_type::SESSION_END));

    // A confirmed crash closes its run. Collect that sample separately.
    let panic_dir = tempfile::tempdir().unwrap();
    let panic_client = start(panic_dir.path(), "http://127.0.0.1:9", "1.0.0");
    crash::record(&panic_client);
    events.extend(crashes(panic_dir.path()));
    let anonymous_id = events[0]["userId"].as_str().unwrap().to_owned();
    // The same sample on every OS.
    let os = format!(
        r#""os":"{}""#,
        crate::lifecycle::node_platform(std::env::consts::OS)
    );
    let mut samples: Vec<(String, String)> = events
        .iter()
        .filter(|e| e["event"]["type"] == event_type::CUSTOM)
        .map(|e| {
            let name = label(e).to_owned();
            let props = e["event"]["properties"]
                .to_string()
                .replace(&anonymous_id, "<anonymous id>")
                .replace(&os, r#""os":"<node platform>""#);
            (
                name.clone(),
                format!(r#"{{"name":{},"properties":{props}}}"#, json!(name)),
            )
        })
        .collect();
    samples.sort();
    let mut names: Vec<&str> = samples.iter().map(|(n, _)| n.as_str()).collect();
    let mut all = event::ALL.to_vec();
    names.dedup();
    all.sort_unstable();
    assert_eq!(names, all, "every name in wire/contract.json is emitted");

    let text: String = samples
        .iter()
        .map(|(_, line)| format!("{line}\n"))
        .collect();
    let path = format!("{}/wire/emitted.jsonl", env!("CARGO_MANIFEST_DIR"));
    if std::env::var_os("FISSION_BLESS").is_some() {
        fs::write(&path, &text).unwrap();
    }
    assert_eq!(
        fs::read_to_string(&path).unwrap_or_default(),
        text,
        "wire/emitted.jsonl is stale: run FISSION_BLESS=1 cargo test"
    );
}
