//! The client behind `app.fission()` and the commands: identity, the
//! session, consent, and one worker thread that owns sending. All windows
//! share it, and it works with no window open.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
        Arc, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use crate::{
    check::check_envelope_json,
    consent::{Consent, ConsentPatch, ConsentValue, SessionConsent},
    contract::{event, event_type},
    crash::{self, SessionMarker},
    envelope::{iso8601, now_ms, Envelope, Event, Properties},
    queue::{Queue, QUEUE_FILE},
    transport::{backoff, Outcome, Transport},
};

/// The SDK queue's defaults: send every 10 s, or as soon as 20 are waiting.
const BATCH_SIZE: usize = 20;
const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
/// The longest one request may take outside an explicit flush.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Settings {
    pub api_key: String,
    pub endpoint: String,
    pub app_version: String,
    pub environment: Option<String>,
    pub dir: PathBuf,
    pub initial_consent: Consent,
    pub consent_override: Option<Consent>,
}

#[derive(Default)]
struct Identity {
    user_id: Option<String>,
    traits: Properties,
}

enum Msg {
    Wake,
    Flush(Duration, Sender<bool>),
    Shutdown(Duration, Sender<bool>),
}

pub(crate) struct Inner {
    pub(crate) dir: PathBuf,
    /// The install's anonymous id, kept in `install.json`.
    user_id: String,
    /// One session per launch.
    pub(crate) session: SessionMarker,
    // Lock before identity or queue, including the worker's batch snapshot.
    pub(crate) consent: Mutex<SessionConsent>,
    pub(crate) started_at: AtomicU64,
    system: Properties,
    identity: Mutex<Identity>,
    pub(crate) queue: Mutex<Queue>,
    /// Set once the panic hook has recorded this run's crash.
    pub(crate) crash_recorded: AtomicBool,
    last_activity: AtomicU64,
    tx: Mutex<Sender<Msg>>,
}

/// Fission analytics for this app. Get it with
/// [`FissionExt::fission`](crate::FissionExt::fission).
#[derive(Clone)]
pub struct Fission {
    pub(crate) inner: Arc<Inner>,
}

/// Locks, recovering the data if another thread panicked while holding it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn saved_user_id(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["userId"].as_str().map(str::to_owned))
}

// Keep in step with uses_identity in the renderer SDK.
const IDENTITY_FIELDS: [&str; 4] = ["identifiedUserId", "userTraits", "groupId", "groupTraits"];

fn identity_event(event: &Event) -> bool {
    matches!(event.name.as_deref(), Some(event::IDENTIFY | "group"))
}

/// Identity is stamped on ordinary activity too. Keep anonymous events when
/// identify permission is withdrawn, and forget all rows with old stamps.
fn enforce_consent(queue: &mut Queue, consent: Consent) -> std::io::Result<()> {
    if consent.analytics == ConsentValue::Denied {
        return queue.clear();
    }
    if consent.identify == ConsentValue::Denied {
        if queue.is_empty() {
            return queue.clear();
        }
        queue.discard(|line| {
            let Ok(envelope) = serde_json::from_str::<Envelope>(line) else {
                return true;
            };
            let event = envelope.event;
            identity_event(&event)
                || event
                    .properties
                    .is_some_and(|p| IDENTITY_FIELDS.iter().any(|key| p.contains_key(*key)))
        })?;
    }
    Ok(())
}

impl Fission {
    /// Opens the state in `settings.dir`, closes a session the last run left
    /// open, starts a new one and the worker that sends.
    pub(crate) fn start(settings: Settings, system: Properties) -> std::io::Result<Self> {
        let dir = settings.dir;
        let opened = fs::create_dir_all(&dir).and_then(|_| {
            SessionConsent::open(&dir, settings.initial_consent, settings.consent_override)
        });
        let mut queue = Queue::open(dir.join(QUEUE_FILE));
        let state = opened
            .and_then(|state| {
                enforce_consent(&mut queue, state.choice)?;
                if state.choice.analytics == ConsentValue::Denied {
                    SessionMarker::remove(&dir)?;
                }
                Ok(state)
            })
            .unwrap_or_else(|_| {
                log::warn!("fission: cannot confirm previous consent, waiting for a new choice");
                let _ = queue.clear();
                let _ = SessionMarker::remove(&dir);
                SessionConsent::unconfirmed(&dir)
            });
        let consent = state.choice;
        let user_id = saved_user_id(&dir.join("install.json"))
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let previous = SessionMarker::read(&dir);
        let now = now_ms();
        let session = SessionMarker {
            session_id: uuid::Uuid::new_v4().to_string(),
            started_at: now,
            last_activity_at: now,
            app_version: settings.app_version,
            environment: settings.environment,
            crashed: false,
        };
        let (tx, rx) = mpsc::channel();
        let client = Self {
            inner: Arc::new(Inner {
                dir,
                user_id,
                session,
                consent: Mutex::new(state),
                started_at: AtomicU64::new(now),
                system,
                identity: Mutex::default(),
                queue: Mutex::new(queue),
                crash_recorded: AtomicBool::new(false),
                last_activity: AtomicU64::new(now),
                tx: Mutex::new(tx),
            }),
        };
        if consent.analytics == ConsentValue::Granted {
            if let Some(previous) = previous {
                client.close_previous(&previous);
            }
            if client.begin_session(&consent).is_err() {
                log::warn!("fission: session storage unavailable, waiting for confirmation");
                client.pause(&mut lock(&client.inner.consent));
            }
        }
        let transport = Transport::new(&settings.endpoint, &settings.api_key);
        let worker = client.clone();
        thread::Builder::new()
            .name("fission".into())
            .spawn(move || worker.run(transport, rx))?;

        Ok(client)
    }

    fn begin_session(&self, consent: &Consent) -> std::io::Result<()> {
        let now = now_ms();
        self.inner.started_at.store(now, Ordering::Relaxed);
        self.inner.last_activity.store(now, Ordering::Relaxed);
        let marker = SessionMarker {
            started_at: now,
            last_activity_at: now,
            ..self.inner.session.clone()
        };
        marker.write(&self.inner.dir)?;
        let id = self.inner.dir.join("install.json");
        if saved_user_id(&id).as_deref() != Some(self.inner.user_id.as_str()) {
            if let Err(e) = fs::write(id, json!({"userId":self.inner.user_id}).to_string()) {
                log::warn!("fission: could not save the install id: {e}");
            }
        }
        let mut props = Properties::new();
        props.insert("system".into(), Value::Object(self.inner.system.clone()));
        props.insert(
            "sdk".into(),
            json!({ "kind": "tauri", "version": env!("CARGO_PKG_VERSION") }),
        );
        props.insert(
            "consent".into(),
            serde_json::to_value(consent).unwrap_or_default(),
        );
        self.emit_with_consent(consent, Event::new(event_type::SESSION_START, None, props));
        Ok(())
    }

    /// The session's id, the same for every window until the app exits.
    pub fn session_id(&self) -> &str {
        &self.inner.session.session_id
    }

    /// Records a custom event. Dropped, with a log line, when analytics
    /// consent is denied or ingest would refuse it.
    pub fn track(&self, name: &str, properties: Option<Value>) {
        let props = match properties {
            None | Some(Value::Null) => Properties::new(),
            Some(Value::Object(map)) => map,
            Some(other) => {
                log::warn!("fission: properties of {name} must be an object, got {other}");
                return;
            }
        };
        self.emit(Event::new(event_type::CUSTOM, Some(name), props));
    }

    /// Sets (or with `None` clears) identity for subsequent activity.
    /// Requires both analytics and identify permission.
    pub fn identify(&self, user_id: Option<String>, traits: Option<Value>) {
        let state = lock(&self.inner.consent);
        let consent = state.choice;
        if consent.analytics != ConsentValue::Granted || consent.identify != ConsentValue::Granted {
            return;
        }
        let traits = match traits {
            Some(Value::Object(map)) => map,
            _ => Properties::new(),
        };
        {
            let mut identity = lock(&self.inner.identity);
            identity.user_id.clone_from(&user_id);
            identity.traits.clone_from(&traits);
        }
        let mut props = Properties::new();
        props.insert("userId".into(), json!(user_id));
        props.insert("traits".into(), Value::Object(traits));
        props.insert(
            "consent".into(),
            serde_json::to_value(consent).unwrap_or_default(),
        );
        if user_id.is_some() {
            props.insert("previousAnonymousId".into(), json!(self.inner.user_id));
        }
        self.emit_with_consent(
            &consent,
            Event::new(event_type::CUSTOM, Some(event::IDENTIFY), props),
        );
    }

    fn pause(&self, state: &mut SessionConsent) {
        *state = SessionConsent::failed(&self.inner.dir);
        *lock(&self.inner.identity) = Identity::default();
        let _ = lock(&self.inner.queue).clear();
        let _ = SessionMarker::remove(&self.inner.dir);
    }

    /// Update a choice and confirm that storage and queue cleanup succeeded.
    /// A failure pauses all categories. Retry the complete choice explicitly.
    pub fn set_consent(&self, patch: ConsentPatch) -> std::io::Result<()> {
        let mut state = lock(&self.inner.consent);
        if state.closed {
            return Err(std::io::Error::other("analytics is closed"));
        }
        let previous = state.choice;
        let mut next = previous;
        next.apply(patch);
        let dir = &self.inner.dir;
        let result = (|| {
            fs::create_dir_all(dir)?;
            // Before regranting, retry any previous failed purge even when
            // memory is empty. Never replay rows from a withdrawn session.
            if previous.analytics == ConsentValue::Denied || next.analytics == ConsentValue::Denied
            {
                lock(&self.inner.queue).clear()?;
                SessionMarker::remove(dir)?;
            } else {
                enforce_consent(&mut lock(&self.inner.queue), next)?;
            }
            state.save(dir, next, patch)?;
            if next.analytics == ConsentValue::Granted && previous.analytics == ConsentValue::Denied
            {
                self.begin_session(&next)?;
            }
            Ok(())
        })();
        if result.is_err() {
            self.pause(&mut state);
        } else if state.choice.analytics == ConsentValue::Denied
            || state.choice.identify == ConsentValue::Denied
        {
            *lock(&self.inner.identity) = Identity::default();
        }
        result
    }

    /// Current effective permissions. All are denied during an unresolved save.
    pub fn consent(&self) -> Consent {
        lock(&self.inner.consent).choice
    }

    /// A previous choice or save could not be confirmed. Ask again before
    /// collecting or showing a saved preference in settings.
    pub fn consent_pending(&self) -> bool {
        lock(&self.inner.consent).pending
    }

    /// Sends everything queued now. True when the queue drained within
    /// `timeout`; false when sending failed or is paused (it retries later).
    pub fn flush(&self, timeout: Duration) -> bool {
        self.retry_queue_write();
        self.ask(timeout, Msg::Flush)
    }

    /// Ends the session: `session_end`, then sends for at most `timeout`.
    /// Called on `RunEvent::Exit`.
    pub(crate) fn shutdown(&self, timeout: Duration) -> bool {
        let mut end = Event::new(event_type::SESSION_END, None, Properties::new());
        end.duration_ms =
            Some(now_ms().saturating_sub(self.inner.started_at.load(Ordering::Relaxed)));
        self.emit(end);
        self.retry_queue_write();
        let drained = self.ask(timeout, Msg::Shutdown);
        let mut state = lock(&self.inner.consent);
        if !state.closed {
            let _ = SessionMarker::remove(&self.inner.dir);
            if state.pending {
                let _ = lock(&self.inner.queue).clear();
            }
        }
        state.finish(&self.inner.dir);
        drained
    }

    fn ask(&self, timeout: Duration, msg: fn(Duration, Sender<bool>) -> Msg) -> bool {
        let (reply, answer) = mpsc::channel();
        if lock(&self.inner.tx).send(msg(timeout, reply)).is_err() {
            return false;
        }
        answer
            .recv_timeout(timeout + Duration::from_millis(500))
            .unwrap_or(false)
    }

    pub(crate) fn emit(&self, event: Event) {
        let state = lock(&self.inner.consent);
        let consent = state.choice;
        self.emit_with_consent(&consent, event);
    }

    /// Keep the consent lock until the row is queued. A simultaneous
    /// withdrawal then either prevents this enqueue or purges the row.
    fn emit_with_consent(&self, consent: &Consent, mut event: Event) {
        if consent.analytics != ConsentValue::Granted {
            return;
        }
        if consent.identify != ConsentValue::Granted {
            if identity_event(&event) {
                return;
            }
            if let Some(p) = &mut event.properties {
                for key in IDENTITY_FIELDS {
                    p.remove(key);
                }
            }
        }
        if event.kind == event_type::CUSTOM && consent.identify == ConsentValue::Granted {
            let identity = lock(&self.inner.identity);
            let mut props = Properties::new();
            if let Some(id) = &identity.user_id {
                props.insert("identifiedUserId".into(), json!(id));
            }
            if !identity.traits.is_empty() {
                props.insert("userTraits".into(), Value::Object(identity.traits.clone()));
            }
            props.extend(event.properties.take().unwrap_or_default());
            event.properties = Some(props);
        }
        let envelope = self.envelope(&self.inner.session, now_ms(), event);
        self.inner.last_activity.store(now_ms(), Ordering::Relaxed);
        self.enqueue(&envelope);
    }

    pub(crate) fn envelope(
        &self,
        session: &SessionMarker,
        at_ms: u64,
        mut event: Event,
    ) -> Envelope {
        if let Some(environment) = &session.environment {
            event
                .properties
                .get_or_insert_with(Properties::new)
                .entry("env")
                .or_insert_with(|| json!(environment));
        }
        Envelope {
            id: uuid::Uuid::new_v4().to_string(),
            user_id: self.inner.user_id.clone(),
            session_id: Some(session.session_id.clone()),
            app_version: Some(session.app_version.clone()),
            timestamp: iso8601(at_ms),
            event,
        }
    }

    fn enqueue(&self, envelope: &Envelope) {
        let Ok(line) = serde_json::to_string(envelope) else {
            return;
        };
        if let Some(v) = check_envelope_json(&line) {
            let name = envelope
                .event
                .name
                .as_deref()
                .unwrap_or(&envelope.event.kind);
            log::warn!("fission: dropped {name}: {} breaks {}", v.field, v.rule);
            return;
        }
        let len = {
            let mut queue = lock(&self.inner.queue);
            if let Err(e) = queue.push(line) {
                log::warn!("fission: could not write the queue: {e}");
            }
            queue.len()
        };
        if len >= BATCH_SIZE {
            let _ = lock(&self.inner.tx).send(Msg::Wake);
        }
    }

    fn retry_queue_write(&self) {
        let state = lock(&self.inner.consent);
        if state.closed || state.choice.analytics != ConsentValue::Granted {
            return;
        }
        if let Err(e) = lock(&self.inner.queue).retry_write() {
            log::warn!("fission: could not write the queue: {e}");
        }
    }

    /// Ends the previous session at its last recorded activity. The panic
    /// hook sets `reason` to `crash` for confirmed crashes.
    fn close_previous(&self, previous: &SessionMarker) {
        let ended = previous.last_activity_at.min(now_ms());
        let mut event = Event::new(
            event_type::SESSION_END,
            None,
            crash::abnormal_end_properties(previous.crashed),
        );
        event.duration_ms = Some(ended.saturating_sub(previous.started_at));
        self.enqueue(&self.envelope(previous, ended, event));
    }

    // ---- the worker thread --------------------------------------------------

    fn run(self, transport: Transport, rx: mpsc::Receiver<Msg>) {
        let now = Instant::now();
        let mut sender = Sending {
            transport,
            failures: 0,
            not_before: now,
            paused_until: now,
            stopped: false,
        };
        let mut next_tick = Instant::now() + FLUSH_INTERVAL;
        let mut marked = self.inner.session.last_activity_at;
        loop {
            let wait = next_tick.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Msg::Wake) => {
                    self.drain(&mut sender, Instant::now() + SEND_TIMEOUT, false);
                }
                Ok(Msg::Flush(timeout, reply)) => {
                    let _ = reply.send(self.drain(&mut sender, Instant::now() + timeout, true));
                }
                Ok(Msg::Shutdown(timeout, reply)) => {
                    let _ = reply.send(self.drain(&mut sender, Instant::now() + timeout, true));
                    return;
                }
                Err(RecvTimeoutError::Timeout) => {
                    next_tick = Instant::now() + FLUSH_INTERVAL;
                    marked = self.touch_marker(marked);
                    self.retry_queue_write();
                    self.drain(&mut sender, Instant::now() + SEND_TIMEOUT, false);
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// Moves the session marker's last activity forward, at most once a tick.
    fn touch_marker(&self, marked: u64) -> u64 {
        let state = lock(&self.inner.consent);
        let consent = state.choice;
        if consent.analytics == ConsentValue::Denied {
            return marked;
        }
        let last = self.inner.last_activity.load(Ordering::Relaxed);
        if last > marked {
            let session = SessionMarker {
                last_activity_at: last,
                started_at: self.inner.started_at.load(Ordering::Relaxed),
                ..self.inner.session.clone()
            };
            if let Err(e) = session.write(&self.inner.dir) {
                log::debug!("fission: could not write the session marker: {e}");
            }
        }
        last
    }

    /// Sends batches from the front until the queue is empty (true), the
    /// deadline passes or a send fails (false). `force` ignores the backoff
    /// wait, for an explicit flush, but not a quota pause.
    fn drain(&self, s: &mut Sending, deadline: Instant, force: bool) -> bool {
        loop {
            let now = Instant::now();
            if s.stopped || now < s.paused_until || (!force && now < s.not_before) {
                return false;
            }
            // Copied out so the queue is not locked during the request.
            let batch: Vec<String> = {
                let state = lock(&self.inner.consent);
                let consent = state.choice;
                let queue = lock(&self.inner.queue);
                if consent.analytics == ConsentValue::Denied || queue.is_empty() {
                    return true;
                }
                queue
                    .batch(BATCH_SIZE)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let refs: Vec<&str> = batch.iter().map(String::as_str).collect();
            match s.transport.send(&refs, left.min(SEND_TIMEOUT)) {
                outcome @ (Outcome::Sent | Outcome::Drop(_)) => {
                    if let Outcome::Drop(status) = outcome {
                        log::warn!(
                            "fission: ingest refused {} events ({status}); dropped",
                            batch.len()
                        );
                    }
                    s.failures = 0;
                    if let Err(e) = lock(&self.inner.queue).acknowledge(&batch) {
                        log::warn!("fission: could not write the queue: {e}");
                    }
                }
                Outcome::AuthStop(status) => {
                    report_rejected_key(status);
                    s.stopped = true;
                    return false;
                }
                Outcome::Paused(pause) => {
                    log::warn!(
                        "fission: over the event quota; holding the queue for {}s",
                        pause.as_secs()
                    );
                    s.paused_until = Instant::now() + pause;
                    return false;
                }
                Outcome::Retry(after) => {
                    s.failures += 1;
                    s.not_before = Instant::now() + after.unwrap_or_else(|| backoff(s.failures));
                    return false;
                }
            }
        }
    }
}

/// Never include the key. A development build prints this even when the app
/// has no logger. A release build only logs it.
fn report_rejected_key(status: u16) {
    let message = format!(
        "fission: the SDK key was rejected ({status}). Nothing is sent until you restart the app \
         with a valid key. Check FISSION_API_KEY against Developers > SDK & Keys in Fission."
    );
    if cfg!(debug_assertions) && !log::log_enabled!(log::Level::Error) {
        // eprintln! panics when stderr is closed.
        let _ = writeln!(std::io::stderr(), "{message}");
    }
    log::error!("{message}");
}

struct Sending {
    transport: Transport,
    failures: u32,
    /// Retry backoff; an explicit flush ignores it.
    not_before: Instant,
    /// Over quota (402); nothing is sent before it.
    paused_until: Instant,
    stopped: bool,
}
