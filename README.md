# tauri-plugin-fission

[![CI](https://github.com/SammySergiDev/tauri-plugin-fission/actions/workflows/ci.yml/badge.svg)](https://github.com/SammySergiDev/tauri-plugin-fission/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/tauri-plugin-fission.svg)](https://crates.io/crates/tauri-plugin-fission)

A Tauri 2 plugin that reports how a desktop app is used: sessions, app
versions, window activity, your own events and a count of fatal Rust panics.
One session, one offline queue and one consent choice are shared by every
window, and your key stays out of JavaScript.

**The plugin is MIT licensed. The service it reports to is not.** Events go to
[Fission](https://fission.gg), a proprietary hosted analytics service with a
[free plan](https://fission.gg/pricing). You need a Fission account to see your
data, and there is no self-hosted edition. This repository holds the plugin only.

## Install

You need Tauri 2.13 or later in the 2.x series and Rust 1.92 or later. The
plugin is for desktop apps on Windows, macOS and Linux. From your app's root:

```sh
cargo add --manifest-path src-tauri/Cargo.toml tauri-plugin-fission@0.1.2
npm install @fissiongg/sdk@0.3.2 @tauri-apps/api@^2
```

The npm package is the webview half. Skip it if you only track from Rust.

## Set up

**1. Register the plugin** in `src-tauri/src/lib.rs`. [Create an app](https://app.fission.gg/signup)
in Fission and set its SDK key as `FISSION_API_KEY` when Cargo compiles. This
example leaves the plugin out when there is no key, and sends nothing until the
user agrees.

```rust
let mut builder = tauri::Builder::default();
if let Some(key) = option_env!("FISSION_API_KEY")
    .map(str::trim)
    .filter(|key| !key.is_empty())
{
    let plugin = tauri_plugin_fission::Builder::new(key)
        .require_consent()
        .build();
    builder = builder.plugin(plugin);
}
```

The key only allows sending events, but anyone with your app can extract it.
Never ship any other Fission token.

**2. Allow your webview to use it.** Add these to the capability of a trusted
local window. `fission:default` would allow all five commands.

```json
["fission:allow-session-id", "fission:allow-track", "fission:allow-set-consent"]
```

**3. Track something.** From the webview:

```ts
import { createTauriAnalytics } from '@fissiongg/sdk/tauri';

const analytics = createTauriAnalytics({});

// From your privacy setting:
analytics.setConsent({ analytics: 'granted' });

// When an export finishes:
analytics.track('export.completed', { format: 'csv' });
```

Or from Rust:

```rust
use serde_json::json;
use tauri_plugin_fission::FissionExt;

app.fission().track("export.completed", Some(json!({ "format": "csv" })));
```

The [full quickstart](https://docs.fission.gg/quickstart/tauri) covers separate
settings windows, testing and checking that events arrive.

## What it collects

**Collection is on by default.** With `.require_consent()`, as above, nothing is
recorded or sent until your app grants consent.

| Sent | Contents |
| --- | --- |
| With every event | A random installation ID, a session ID, an event ID, your app's version and the time |
| Session start | Operating system, kernel version (macOS and Linux), CPU architecture and core count, locale (when set in the environment), plugin version and the consent choice |
| Session end | How long it lasted, and whether the previous run crashed or stopped without exiting |
| App and window events | Ready, resumed and exit. Window created, destroyed, focused and blurred, with the window's Tauri label |
| `app.crash` | That a panic ended the app, and the operating system. No panic message, stack trace or memory dump |
| Your own events | The names and properties you pass to `track` |
| `identify`, if you call it | The user ID and traits you pass, added to later events |

`.track_focus(false)` turns off focus events and `.capture_crashes(false)` turns off
crash counts. The plugin does not collect file names, window titles or typed text
by itself. Do not put them in your own events. The npm package adds no events in
the setup above. Its optional `trackTauriUpdater` helper reports update checks,
downloads and their error messages.

The installation ID stays the same between launches. Fission can also derive an
approximate location from the network connection. It does not add the IP address
to stored events. See the [privacy notice](https://fission.gg/privacy) and the
[consent guide](https://docs.fission.gg/guide/privacy#tauri).

**On the user's device**, the plugin keeps four files in the `fission` folder of
your app's data directory: `install.json`, `consent.json`, `session.json` and the
unsent events in `queue.jsonl`. Withdrawing analytics consent deletes the unsent
events. If the choice cannot be saved, `set_consent` returns an error and
collection stops for that run, but the earlier choice can apply again at the next
launch. The npm package's `setConsent` only logs that error. To show the user a
retry, call the command yourself and handle the rejection:

```ts
import { invoke } from '@tauri-apps/api/core';

await invoke('plugin:fission|set_consent', { patch: { analytics: 'denied' } });
```

A network failure does not stop your app. Up to 1,000 events wait on disk and are
sent later. Past that, the oldest are dropped.

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md)
explains how to run the tests and how an accepted change reaches crates.io.
Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © 2026 A.C.N. 699 749 570 PTY LTD, the company that operates Fission.
