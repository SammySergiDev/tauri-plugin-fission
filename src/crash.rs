//! Crash capture with the `app.crash` contract and the session
//! marker that lets the next launch close a session the process never ended.
//!
//! The panic hook chains the previous hook. Before that runs, a fatal panic
//! marks the session crashed and writes one `app.crash` envelope to the queue
//! file synchronously, so both are on disk even if the process aborts; the
//! next launch sends them. The event carries no message, backtrace or
//! minidump: pair the plugin with Sentry for those.

use std::{
    fs, io,
    path::Path,
    sync::{atomic::Ordering, Arc, TryLockError},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    check::check_envelope_json,
    client::{Fission, Inner},
    consent::ConsentValue,
    contract::{event, event_type},
    envelope::{now_ms, Event, Properties},
    lifecycle::node_platform,
    queue::{append_line, remove_if_present, QUEUE_FILE},
};

/// The open session, in `session.json` until the session ends cleanly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionMarker {
    pub session_id: String,
    pub started_at: u64,
    pub last_activity_at: u64,
    pub app_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Set by the panic hook when the main thread panicked.
    #[serde(default)]
    pub crashed: bool,
}

const MARKER: &str = "session.json";

impl SessionMarker {
    pub fn read(dir: &Path) -> Option<Self> {
        let text = fs::read_to_string(dir.join(MARKER)).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let tmp = dir.join("session.json.tmp");
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        fs::rename(tmp, dir.join(MARKER))
    }

    pub fn remove(dir: &Path) -> io::Result<()> {
        remove_if_present(&dir.join(MARKER))?;
        remove_if_present(&dir.join("session.json.tmp"))
    }
}

/// The properties of the `session_end` that closes a session the last run
/// left open. Reports `unclean_exit` unless a `crash` was confirmed.
pub(crate) fn abnormal_end_properties(crashed: bool) -> Properties {
    let mut props = Properties::new();
    props.insert("abnormal".into(), json!(true));
    props.insert(
        "reason".into(),
        json!(if crashed { "crash" } else { "unclean_exit" }),
    );
    props
}

/// The `app.crash` properties, exactly the catalog's (`EVENT.app_crash`):
/// short machine labels, no panic message and no stack. `exit_code` is left
/// out: a panic hook runs before the process has one.
pub(crate) fn crash_properties() -> Properties {
    let mut props = Properties::new();
    props.insert("process_type".into(), json!("main"));
    props.insert("reason".into(), json!("panic"));
    props.insert("fatal".into(), json!(true));
    props.insert("os".into(), json!(node_platform(std::env::consts::OS)));
    props
}

/// Installs the hook, chaining the one before it. A panic on the main
/// thread (or any panic with `panic = "abort"`) ends the app, so it is a
/// crash; a panic on another thread only ends that thread, and the app and
/// its session go on, so it records nothing.
pub(crate) fn install_panic_hook(client: &Fission) {
    let inner = Arc::downgrade(&client.inner);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let fatal = cfg!(panic = "abort") || thread::current().name() == Some("main");
        if let (true, Some(inner)) = (fatal, inner.upgrade()) {
            record(&Fission { inner });
        }
        previous(info);
    }));
}

/// How long the hook waits for the worker to let go of the queue before it
/// writes past it.
const QUEUE_WAIT: Duration = Duration::from_millis(200);

/// Marks the session crashed and writes its one `app.crash` to disk now, so
/// the next launch closes the session with `reason: "crash"` and sends the
/// event with the crashed run's session id, app version and time. A run
/// ends at its first crash, so it records one, well inside the SDK's
/// `CRASH_LIMITS.perRun`.
pub(crate) fn record(client: &Fission) {
    let inner: &Inner = &client.inner;
    // A panic can originate in the thread holding the consent lock. Never
    // deadlock the panic hook or record a crash while consent is changing.
    let Ok(mut consent) = inner.consent.try_lock() else {
        return;
    };
    if consent.choice.analytics != ConsentValue::Granted
        || inner.crash_recorded.swap(true, Ordering::SeqCst)
    {
        return;
    }
    let crashed = SessionMarker {
        crashed: true,
        started_at: inner.started_at.load(Ordering::Relaxed),
        last_activity_at: now_ms(),
        ..inner.session.clone()
    };
    let _ = crashed.write(&inner.dir);
    let event = Event::new(
        event_type::CUSTOM,
        Some(event::APP_CRASH),
        crash_properties(),
    );
    let envelope = client.envelope(&inner.session, now_ms(), event);
    let Ok(line) = serde_json::to_string(&envelope) else {
        return;
    };
    if check_envelope_json(&line).is_some() {
        consent.finish(&inner.dir);
        return;
    }
    // The worker holds the queue only for a moment; the panicking thread may
    // hold it itself, and then the line goes straight to the file, which the
    // next launch reads.
    let waited = Instant::now();
    loop {
        match inner.queue.try_lock() {
            Ok(mut queue) => {
                let _ = queue.push(line);
                break;
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let _ = poisoned.into_inner().push(line);
                break;
            }
            Err(TryLockError::WouldBlock) if waited.elapsed() < QUEUE_WAIT => {
                thread::sleep(Duration::from_millis(2));
            }
            Err(TryLockError::WouldBlock) => {
                let _ = append_line(&inner.dir.join(QUEUE_FILE), &line);
                break;
            }
        }
    }
    consent.finish(&inner.dir);
}
