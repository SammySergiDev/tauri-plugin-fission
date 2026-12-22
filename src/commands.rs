//! The webview's commands, `plugin:fission|<name>`, which `@fissiongg/sdk/tauri`
//! calls. Each forwards to [`Fission`]. A dropped event (consent denied, or
//! an envelope ingest would refuse) is not an error: an `Err` makes the JS
//! entry fall back to its browser client, so it is kept for real failures.

use std::time::Duration;

use serde_json::Value;
use tauri::{command, AppHandle, Runtime};

use crate::{ConsentPatch, FissionExt};

/// How long `flush` from the webview may wait.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

#[command]
pub(crate) fn track<R: Runtime>(app: AppHandle<R>, name: String, properties: Option<Value>) {
    app.fission().track(&name, properties);
}

#[command]
pub(crate) fn identify<R: Runtime>(
    app: AppHandle<R>,
    user_id: Option<String>,
    traits: Option<Value>,
) {
    app.fission().identify(user_id, traits);
}

#[command]
pub(crate) fn set_consent<R: Runtime>(
    app: AppHandle<R>,
    patch: ConsentPatch,
) -> Result<(), String> {
    app.fission().set_consent(patch).map_err(|e| e.to_string())
}

#[command]
pub(crate) fn flush<R: Runtime>(app: AppHandle<R>) -> bool {
    app.fission().flush(FLUSH_TIMEOUT)
}

#[command]
pub(crate) fn session_id<R: Runtime>(app: AppHandle<R>) -> Option<String> {
    Some(app.fission().session_id().to_owned())
}
