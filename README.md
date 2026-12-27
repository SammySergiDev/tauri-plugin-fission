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
cargo add --manifest-path src-tauri/Cargo.toml tauri-plugin-fission@0.3.2
npm install @fissiongg/sdk@0.5.3 @tauri-apps/api@^2
```

The npm package is the webview half. Skip it if you only track from Rust.

On Windows on ARM, add **C++ Clang Compiler for Windows** in the Visual Studio
Installer first. One of the plugin's dependencies compiles C code.

Upgrading? Read what changes from [0.3.0](#upgrading-from-030),
[0.2.0](#upgrading-from-020) or [0.1.2](#upgrading-from-012) before you ship.

## Set up

**1. Register the plugin** in `src-tauri/src/lib.rs`. [Create an app](https://app.fission.gg/signup)
in Fission and copy its SDK key from **Developers → SDK & Keys**. Rust reads the
key when it **compiles**, so set it in the terminal that starts or builds the app.

| Terminal | Command |
| --- | --- |
| macOS or Linux | `export FISSION_API_KEY="your SDK key"` |
| Windows PowerShell | `$env:FISSION_API_KEY = "your SDK key"` |
| Windows Command Prompt | `set "FISSION_API_KEY=your SDK key"` |

This example leaves the plugin out when there is no key, and sends nothing until
the user agrees.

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
} else if cfg!(debug_assertions) {
    eprintln!("Fission is off. Set FISSION_API_KEY in this terminal and start the app again.");
}
```

The key only allows sending events, but anyone with your app can extract it.
Never ship any other Fission token. During development, the plugin prints a
message in the terminal when Fission rejects the key.

**2. Allow your webview to use it.** Add these to the capability of a trusted
local window. `fission:default` would allow all five commands.

```json
["fission:allow-track", "fission:allow-set-consent"]
```

Add `fission:allow-session-id` if you read the session ID, or if you use
`@fissiongg/sdk` 0.3.2 or earlier.

**3. Track something.** From the webview:

```ts
import { createTauriAnalytics } from '@fissiongg/sdk/tauri';

const analytics = createTauriAnalytics({});

// From your privacy setting. False means the choice was not saved.
const saved = await analytics.saveConsent({ analytics: 'granted' });

// When an export finishes:
analytics.track('export.completed', { format: 'csv' });
```

Or from Rust:

```rust
use serde_json::json;
use tauri_plugin_fission::FissionExt;

app.fission().track("export.completed", Some(json!({ "format": "csv" })));
```

The quickstart has a [ready-made consent checkbox](https://docs.fission.gg/quickstart/tauri#consent).
It also covers separate settings windows, testing and checking that events arrive.

## Production and Development

Use one app and one key for every build. Fission keeps labelled test events in a
separate **Development** report, and both reports count toward your usage.

| Build | Report |
| --- | --- |
| `tauri dev` | Development |
| `tauri build`, including `--debug` and release profiles with debug assertions | Production |
| Any build with `.environment("development")` on the Rust builder | Development |
| Any build with `.environment("production")` on the Rust builder | Production |

The plugin labels a run by itself only when `tauri::is_dev()` is true **and** Rust
debug assertions are on. The label is the `env` property on each event. An event's
own `env` wins, so leave it off individual events to keep a session in one report.
A label does not grant consent or stop delivery.
[How labels work](https://docs.fission.gg/guide/environments)

## What it collects

**Collection is on by default.** With `.require_consent()`, as above, nothing is
recorded or sent until your app grants consent.

| Sent | Contents |
| --- | --- |
| With every event | A random installation ID, a session ID, an event ID, your app's version, the time and an `env` label when one is set |
| Session start | Operating system, kernel version when available (on Windows from plugin 0.3.2), CPU architecture and core count, locale (when set in the environment), your app's version, plugin version, the consent choice and whether it is a debug build |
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
events. A request already on its way can still arrive.

A saved choice survives a normal exit, a force quit and a crash. If a change
cannot be saved, `saveConsent` returns `false`, collection stops, and it stays
off after a restart until a retry succeeds. Show the user a retry.

There is one limit. If nothing in that folder can be written, not even the
existing consent file, the plugin cannot record the change, and an earlier choice
can apply again at a later launch. To cover that, keep the choice in your own settings and
pass it at startup. It can only narrow what is allowed.

```rust
use tauri_plugin_fission::{Builder, Consent};

// `saved_choice` is the full Consent from your own settings, if you have one.
let plugin = Builder::new(key)
    .require_consent()
    .consent_override(saved_choice.unwrap_or_else(Consent::denied))
    .build();
```

A network failure does not stop your app. Up to 1,000 events wait on disk and are
sent later. Past that, the oldest are dropped.

## Upgrading from 0.3.0

Update the version and lockfile; consent gates and Rust APIs are unchanged.

- Queue rewrites use fewer disk writes and still sync to disk before replacing
  the queue file. Queue limits and event fields are unchanged.
- A record with invalid UTF-8 no longer hides valid queued events. If a write
  leaves an incomplete record, the next event is stored separately.
- The plugin retries events it couldn't write on an explicit flush, the periodic
  worker tick and normal shutdown, even while the network is offline. Events
  can still be lost if the disk remains unavailable or the process is killed
  before a successful write.

## Upgrading from 0.2.0

**`tauri dev` runs move to the Development report.** In 0.2.0 they went to
Production, so expect Production counts to drop by your own test activity. Every
`tauri build` stays in Production. Use `.environment("production")` to keep the old
behaviour. Events you already sent do not move.

If your events carry an `env` property of their own, it still wins over the label.
Rename it if it means something else in your app.

Saved consent choices and unsent events carry over. There is nothing to ask again.

## Upgrading from 0.1.2

**Collection starts off for everyone who already has your app**, including people
who opted in and apps that do not use `.require_consent()`. A choice saved by
0.1.2 can look the same as an opt-out that failed to save, so 0.2.0 does not trust
it. Events 0.1.2 had not sent yet are discarded.

Ask once after the update. In Rust, `app.fission().consent_pending()` tells you
when, with `tauri_plugin_fission::FissionExt` imported. Expect reported activity to
dip until people answer. New installations are unaffected, and later launches
keep the new choice.

## Contributing

Bug reports and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md)
explains how to run the tests and how an accepted change reaches crates.io.
Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © 2026 A.C.N. 699 749 570 PTY LTD, the company that operates Fission.
