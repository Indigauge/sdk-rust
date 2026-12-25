# Indigauge Core

Foundation crate for the Indigauge Rust SDK. It provides the shared building blocks that other crates build on:

- Event macros (`ig_info!`, `ig_warn!`, `ig_error!`, etc.) with compile-time validation of `namespace.event` names.
- Pluggable dispatcher so host environments (Bevy, servers, tools) decide how events are queued or sent.
- Optional tracing layer that forwards tracing spans/events to Indigauge.
- Optional panic handler that captures crashes as events (native targets).
- Hardware helpers (CPU/RAM bucketing, CPU name coarsening) for lightweight device context.
- Framework-agnostic runtime clients (`IndigaugeRuntimeClient` async + `IndigaugeBlockingRuntimeClient` native blocking).

## Quick start

```rust,ignore
use indigauge_core::{ig_info, set_event_dispatcher};
use serde_json::Value;

fn dispatcher(_level: &'static str, etype: &str, meta: Option<Value>, _file: &'static str, _line: u32, _module: &'static str) -> bool {
  println!("Dispatch {etype} with meta: {meta:?}");
  true
}

fn main() {
  set_event_dispatcher(dispatcher);
  ig_info!("game.start", { "build": "dev" });
}
```

## Features

- `panic_handler` — capture panics as events (native targets only).
- `tracing` — expose `IndigaugeLayer` and `IndigaugeSink` to ship tracing events.

When `panic_handler` is enabled, the config-based panic hook also attempts to flush tracked pending events as a batch before sending the crash event and ending the session.

## Framework-agnostic runtime usage

Use `indigauge-core` directly when integrating with engines beyond Bevy (e.g. ggez, macroquad, Fyrox).

```rust,no_run
use indigauge_core::runtime::IndigaugeBlockingRuntimeClient;
use indigauge_core::types::{EventPayload, IndigaugeConfig};

let config = IndigaugeConfig::new("My Game", "PUBLIC_KEY", "1.0.0");
let sdk = IndigaugeBlockingRuntimeClient::new(config);

let event = EventPayload::new("game.start", "info", None, 0);
let request = sdk.event("SESSION_TOKEN", &event)?;
let _response = sdk.send(request)?;
# Ok::<(), Box<dyn std::error::Error>>(())
```

If you build your own engine adapter, call `clear_pending_event_count` after draining/sending queued events so crash-time flush only includes unsent events.

## License

Dual-licensed under MIT or Apache-2.0.

## Remote config and experiment exposure

Remote config is opt-in and session-scoped. For an async engine create an
`IndigaugeRuntimeClient`, then start the normal analytics session with
explicit player consent and your stable player ID. Only after obtaining its
real session token:

```rust,ignore
use indigauge_core::prelude::*;
use indigauge_core::state::set_telemetry_consent;

// Existing runtime client and successful StartSessionResponse:
set_telemetry_consent(true); // only after the player has agreed
let remote = runtime.remote_config();
remote.sync_session(Some(&session_response.session_token));
let snapshot = remote.refresh().await?;
let show_tutorial = snapshot.boolean("tutorial.enabled", false);
let steps = snapshot.number("tutorial.steps", 3.0);
let theme = snapshot.string("hud.theme", "classic");
let options = snapshot.json("hud.options", serde_json::json!({}));

// Capture the exact assignment at the point you actually apply it.
if let Some(ticket) = snapshot.exposure_ticket("01900000-0000-7000-8000-000000000001") {
    // Apply the assigned treatment/control to gameplay here, then report
    // the exposure BEFORE related conversion telemetry.
    remote.record_exposure(ticket).await?;
}

// On end, logout, identity change, or consent withdrawal:
remote.sync_session(None);
set_telemetry_consent(false); // if consent was withdrawn
```

`RemoteConfigClient::new(config)` is also available for standalone use with
the existing SDK session flow. Use `sync_session(Some(token))` only for the
token from a successful session response, never the game key. Call
`sync_session(None)` at session end. Tokens are never persisted by this
client. The same client instance must be retained for a session.

Refresh is explicitly requested, not automatic. Schedule it at a useful
boundary (e.g. main menu, level load); do not poll every frame. Missing or
wrongly typed values use your bundled defaults, and a successful response
replaces the whole snapshot. A failed request invalidates remote values.
Previously held snapshots become unavailable on replacement, consent
transition, session change, or failure. No configuration is read from disk. Remote JSON decoding is limited to 512 KiB; requests use the SDK transport timeout and the server also bounds configuration size.
One operation at a time is allowed; repeated refreshes have a two-second
minimum interval and failures back off for at least five seconds, honoring numeric
Retry-After. A 401/403 blocks requests until a new session; 409 refreshes
instead of replaying or manufacturing an exposure. Fetching or reading never
records exposure. Exposure deduplication is authoritative on the server; report only when the assigned variant has actually been applied, not every frame. Both first and repeated exposure responses are successful
(`Recorded` or `AlreadyRecorded`).

The client checks session and consent epochs before a request and before
applying the response. Ending a session/withdrawing consent invalidates local
data immediately; an already-transmitted request cannot be recalled.
Do not put secrets or sensitive data in remote config, since configuration
is sent to clients.

Native Rust test: `cargo test -p indigauge-core --test remote_config_http`
uses only a loopback mock HTTP server.

### Session timestamp compatibility

The legacy `state::get_session_start_instant() -> Option<&'static Instant>`
retains the original first-ever session timestamp and reference for
source compatibility. It is deprecated because that timestamp is not an
active-session indicator after rollover. New integrations should use
`state::get_active_session_start_instant() -> Option<Instant>`, which is
cleared at session end and updated on a later session start.
