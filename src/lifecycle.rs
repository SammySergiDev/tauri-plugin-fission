//! App and window lifecycle: the `system` context `session_start` carries,
//! and the Tauri run events the plugin records.

use std::time::Duration;

use serde_json::json;
use tauri::{RunEvent, WindowEvent};

use crate::{
    client::Fission,
    contract::{event, event_type},
    envelope::{Event, Properties},
};

/// How long `RunEvent::Exit` waits for the last events to send.
pub const EXIT_FLUSH: Duration = Duration::from_secs(2);

/// Node's `process.platform` for this OS, which the dashboard
/// reads from `system.os`.
pub fn node_platform(os: &str) -> &str {
    match os {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Node's `process.arch` for this CPU.
pub fn node_arch(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

/// The stable label `@fissiongg/sdk` puts in `system.platform`.
fn platform_label(os: &str) -> &str {
    match os {
        "macos" | "windows" | "linux" => os,
        _ => "other",
    }
}

/// The kernel release, as Node's `os.release()` reports it on Unix.
#[cfg(unix)]
fn os_version() -> Option<String> {
    // SAFETY: `uname` fills the zeroed struct; `release` is NUL-terminated.
    unsafe {
        let mut name: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut name) != 0 {
            return None;
        }
        let release = std::ffi::CStr::from_ptr(name.release.as_ptr());
        Some(release.to_string_lossy().into_owned())
    }
}

#[cfg(not(unix))]
fn os_version() -> Option<String> {
    None
}

/// `en_GB.UTF-8` -> `en-GB`, from the usual locale variables.
fn locale() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty() && v != "C" && v != "POSIX")
        .map(|v| {
            v.split(['.', '@'])
                .next()
                .unwrap_or_default()
                .replace('_', "-")
        })
}

/// The `system` object, in the shape `@fissiongg/sdk` sends
/// (the fields a Rust process can read without more dependencies).
pub fn system_context(app_version: &str) -> Properties {
    let os = std::env::consts::OS;
    let mut system = Properties::new();
    system.insert("os".into(), json!(node_platform(os)));
    system.insert("platform".into(), json!(platform_label(os)));
    if let Some(v) = os_version() {
        system.insert("osVersion".into(), json!(v));
    }
    system.insert("arch".into(), json!(node_arch(std::env::consts::ARCH)));
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    system.insert("cpuCount".into(), json!(cpus));
    if let Some(l) = locale() {
        system.insert("locale".into(), json!(l));
    }
    system.insert("appVersion".into(), json!(app_version));
    // Session-level evidence lets activation exclude debug desktop builds.
    if cfg!(debug_assertions) {
        system.insert("isDevelopment".into(), json!(true));
    }
    system
}

fn window_props(label: &str) -> Properties {
    let mut props = Properties::new();
    props.insert("label".into(), json!(label));
    props
}

fn record(client: &Fission, name: &str, props: Properties) {
    client.emit(Event::new(event_type::CUSTOM, Some(name), props));
}

/// `on_window_ready`: a window was created.
pub fn window_created(client: &Fission, label: &str) {
    record(client, event::TAURI_WINDOW_CREATED, window_props(label));
}

/// `on_event`: records the run events the catalog lists, and on `Exit` ends
/// the session and sends what is left for at most [`EXIT_FLUSH`].
pub fn on_run_event(client: &Fission, run_event: &RunEvent, track_focus: bool) {
    match run_event {
        RunEvent::Ready => record(client, event::TAURI_APP_READY, Properties::new()),
        RunEvent::Resumed => record(client, event::TAURI_APP_RESUMED, Properties::new()),
        RunEvent::WindowEvent { label, event, .. } => {
            on_window_event(client, label, event, track_focus)
        }
        RunEvent::Exit => {
            record(client, event::TAURI_APP_EXIT, Properties::new());
            client.shutdown(EXIT_FLUSH);
        }
        _ => {}
    }
}

/// A window was destroyed, or gained or lost focus.
pub fn on_window_event(
    client: &Fission,
    label: &str,
    window_event: &WindowEvent,
    track_focus: bool,
) {
    let name = match window_event {
        WindowEvent::Destroyed => event::TAURI_WINDOW_DESTROYED,
        WindowEvent::Focused(true) if track_focus => event::TAURI_WINDOW_FOCUSED,
        WindowEvent::Focused(false) if track_focus => event::TAURI_WINDOW_BLURRED,
        _ => return,
    };
    record(client, name, window_props(label));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_and_arch_use_node_names() {
        assert_eq!(node_platform("macos"), "darwin");
        assert_eq!(node_platform("windows"), "win32");
        assert_eq!(node_platform("linux"), "linux");
        assert_eq!(node_arch("x86_64"), "x64");
        assert_eq!(node_arch("aarch64"), "arm64");
        assert_eq!(platform_label("freebsd"), "other");
    }

    #[test]
    fn system_context_has_the_metrics_ts_fields() {
        let system = system_context("1.4.0");
        assert_eq!(system["os"], node_platform(std::env::consts::OS));
        assert_eq!(system["appVersion"], "1.4.0");
        assert_eq!(
            system.get("isDevelopment"),
            cfg!(debug_assertions).then_some(&json!(true))
        );
        assert!(system["cpuCount"].as_u64().unwrap() >= 1);
        #[cfg(unix)]
        assert!(system["osVersion"].is_string());
    }
}
