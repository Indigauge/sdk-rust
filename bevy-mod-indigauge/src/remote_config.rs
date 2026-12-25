use bevy::{ecs::system::SystemParam, prelude::*};
use indigauge_core::{
  remote_config::{ExposureOutcome, ExposureTicket, RemoteConfigClient, RemoteConfigError, RemoteConfigSnapshot},
  state::{get_active_session_start_instant, telemetry_consent_granted},
  types::{IndigaugeConfig, IndigaugeMode},
};

#[cfg(feature = "consent")]
use crate::consent::resources::IndigaugeConsentState;
use crate::{config::IndigaugeModeResource, http_runtime::AsyncRequest, session::resources::SessionApiKey};

type RefreshResult = Result<(), RemoteConfigError>;
type ExposureResult = Result<ExposureOutcome, RemoteConfigError>;

/// Per-App service; use [IndigaugeRemoteConfig] to access the active session.
#[derive(Resource)]
pub struct RemoteConfigService {
  client: RemoteConfigClient,
  refresh: AsyncRequest<RefreshResult>,
  exposure: AsyncRequest<ExposureResult>,
}

impl RemoteConfigService {
  pub(crate) fn new(config: IndigaugeConfig) -> Self {
    Self {
      client: RemoteConfigClient::new(config),
      refresh: AsyncRequest::Idle,
      exposure: AsyncRequest::Idle,
    }
  }

  pub(crate) fn clear(&mut self) {
    self.client.sync_session(None);
    self.clear_requests();
  }

  fn clear_requests(&mut self) {
    self.refresh = AsyncRequest::Idle;
    self.exposure = AsyncRequest::Idle;
  }
}

/// Nonblocking configuration and experiment access. Fetch and exposure are
/// explicit; reading a value never records exposure.
#[derive(SystemParam)]
pub struct IndigaugeRemoteConfig<'w> {
  service: ResMut<'w, RemoteConfigService>,
  mode: Res<'w, IndigaugeModeResource>,
  key: Option<Res<'w, SessionApiKey>>,
  #[cfg(feature = "consent")]
  consent: Res<'w, IndigaugeConsentState>,
}

impl IndigaugeRemoteConfig<'_> {
  fn synchronize(&mut self) -> bool {
    let active = matches!(**self.mode, IndigaugeMode::Live)
      && get_active_session_start_instant().is_some()
      && telemetry_consent_granted();
    #[cfg(feature = "consent")]
    let active = active && self.consent.is_accepted();
    let token = self.key.as_ref().filter(|_| active).map(|key| key.0.as_str());
    if self.service.client.sync_session(token) || token.is_none() {
      self.service.clear_requests();
    }
    token.is_some()
  }

  /// Read current values, falling back to local defaults. Obtain the snapshot
  /// at point of use; core invalidates stale views on scope change.
  pub fn snapshot(&mut self) -> RemoteConfigSnapshot {
    self.synchronize();
    self.service.client.snapshot()
  }

  /// Queue a resolve for the active, consenting live session. Returns false
  /// when ineligible or when a refresh is pending.
  pub fn refresh(&mut self) -> bool {
    if !self.synchronize() || self.service.refresh.is_pending() {
      return false;
    }
    let request = self.service.client.refresh();
    self.service.refresh = AsyncRequest::spawn(async move { request.await.map(|_| ()) });
    true
  }

  /// Queue the exact ticket from the variant actually applied in gameplay.
  /// Returns false when ineligible or when an exposure is pending.
  pub fn record_exposure(&mut self, ticket: ExposureTicket) -> bool {
    if !self.synchronize() || self.service.exposure.is_pending() {
      return false;
    }
    let client = self.service.client.clone();
    self.service.exposure = AsyncRequest::spawn(async move { client.record_exposure(ticket).await });
    true
  }

  /// Consume the latest completed refresh result once.
  pub fn take_refresh_result(&mut self) -> Option<RefreshResult> {
    self.synchronize();
    self.service.refresh.take_result()
  }

  /// Consume the latest completed exposure result once, before emitting
  /// related conversion telemetry.
  pub fn take_exposure_result(&mut self) -> Option<ExposureResult> {
    self.synchronize();
    self.service.exposure.take_result()
  }
}

pub(crate) fn maintain_remote_config(mut remote: IndigaugeRemoteConfig) {
  remote.synchronize();
}
#[cfg(all(
  test,
  feature = "consent",
  not(target_family = "wasm"),
  not(feature = "feedback_egui")
))]
mod tests {
  use super::*;
  use crate::{config::IndigaugeConfigResource, consent::resources::IndigaugeConsentChoice, prelude::*};
  use bevy::{
    ecs::system::RunSystemOnce,
    render::{
      RenderPlugin,
      settings::{RenderCreation, WgpuSettings},
    },
  };
  use indigauge_core::state::{clear_session_start_instant, set_session_start_instant, set_telemetry_consent};
  use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
  };

  fn read_request(stream: &mut TcpStream) -> String {
    stream.set_nonblocking(false).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
      let n = stream.read(&mut buf).unwrap();
      if n == 0 {
        break;
      }
      data.extend_from_slice(&buf[..n]);
      if let Some(header_end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
        let headers = String::from_utf8_lossy(&data[..header_end]);
        let length = headers
          .lines()
          .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
              value.trim().parse::<usize>().ok()
            } else {
              None
            }
          })
          .unwrap_or(0);
        if data.len() >= header_end + 4 + length {
          break;
        }
      }
    }
    String::from_utf8(data).unwrap()
  }

  fn mock_server() -> (String, mpsc::Receiver<String>, mpsc::Sender<()>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (requests_tx, requests_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
      let deadline = Instant::now() + Duration::from_secs(15);
      let mut resolved = false;
      let mut count = 0;
      loop {
        let mut stream = match listener.accept() {
          Ok((stream, _)) => stream,
          Err(e) if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
            thread::sleep(Duration::from_millis(5));
            continue;
          },
          Err(_) => break,
        };
        let request = read_request(&mut stream);
        requests_tx.send(request.clone()).unwrap();
        let body = if request.starts_with("POST /v1/remote-config/resolve ") {
          if resolved {
            // Hold this response while the app withdraws consent.
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
          }
          resolved = true;
          r#"{"revision":7,"values":{"tutorial.enabled":true,"tutorial.steps":3,"hud.theme":"compact"},"assignments":[{"experimentId":"01900000-0000-7000-8000-000000000001","variant":"treatment"}]}"#
        } else {
          assert!(request.starts_with("POST /v1/remote-config/exposure "));
          r#"{"recorded":true}"#
        };
        let _ = write!(
          stream,
          "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
          body.len(),
          body
        );
        count += 1;
        if count == 3 {
          break;
        }
      }
    });
    (url, requests_rx, release_tx, handle)
  }

  fn wait_for_refresh(app: &mut App) -> RefreshResult {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      app.update();
      if let Some(outcome) = app
        .world_mut()
        .run_system_once(|mut remote: IndigaugeRemoteConfig| remote.take_refresh_result())
        .unwrap()
      {
        return outcome;
      }
      assert!(Instant::now() < deadline, "refresh did not finish");
      thread::sleep(Duration::from_millis(10));
    }
  }

  // Run this targeted test separately from existing process-global telemetry tests.
  #[test]
  #[ignore = "uses process-global session and consent; run in isolation"]
  fn remote_config_bevy_public_api() {
    const EXPERIMENT: &str = "01900000-0000-7000-8000-000000000001";
    let (base, requests, release, server) = mock_server();
    let mut app = App::new();
    app.add_plugins(
      DefaultPlugins
        .set(WindowPlugin {
          primary_window: None,
          exit_condition: bevy::window::ExitCondition::DontExit,
          close_when_requested: false,
          ..default()
        })
        .set(RenderPlugin {
          render_creation: RenderCreation::Automatic(Box::new(WgpuSettings {
            backends: None,
            ..default()
          })),
          ..default()
        })
        .disable::<bevy::winit::WinitPlugin>(),
    );
    app.add_plugins(
      IndigaugePlugin::<EmptySessionMeta>::new("mock-public-key", "ig-remote-config-local-test", "1.0.0")
        .mode(IndigaugeMode::Disabled),
    );
    let config = IndigaugeConfig::new("ig-remote-config-local-test", "mock-public-key", "1.0.0").with_api_base(base);
    app
      .insert_resource(IndigaugeConfigResource(config.clone()))
      .insert_resource(RemoteConfigService::new(config));
    app.insert_resource(IndigaugeConsentState {
      choice: IndigaugeConsentChoice::Declined,
      persist_to_disk: false,
    });
    app.update();
    let before = app
      .world_mut()
      .run_system_once(|mut remote: IndigaugeRemoteConfig| {
        assert!(!remote.refresh());
        remote.snapshot()
      })
      .unwrap();
    assert_eq!(before.revision(), None);
    assert!(before.boolean("missing", true));
    assert!(requests.try_recv().is_err());

    clear_session_start_instant();
    set_session_start_instant(Instant::now()).unwrap();
    app.insert_resource(IndigaugeModeResource(IndigaugeMode::Live));
    app.insert_resource(SessionApiKey::new("mock-session-token"));
    app.insert_resource(IndigaugeConsentState {
      choice: IndigaugeConsentChoice::Accepted,
      persist_to_disk: false,
    });
    set_telemetry_consent(true);
    app
      .world_mut()
      .run_system_once(|mut remote: IndigaugeRemoteConfig| {
        assert!(remote.refresh());
        assert!(!remote.refresh(), "duplicate request must be coalesced");
      })
      .unwrap();
    assert_eq!(wait_for_refresh(&mut app), Ok(()));
    let request = requests
      .recv_timeout(Duration::from_secs(1))
      .unwrap()
      .to_ascii_lowercase();
    assert!(request.contains("x-indigauge-key: mock-session-token"));
    assert!(request.contains("x-indigauge-user-consent: true"));
    let snapshot = app
      .world_mut()
      .run_system_once(|mut remote: IndigaugeRemoteConfig| remote.snapshot())
      .unwrap();
    assert_eq!(snapshot.revision(), Some(7));
    assert!(snapshot.boolean("tutorial.enabled", false));
    assert_eq!(snapshot.number("tutorial.steps", 0.0), 3.0);
    assert_eq!(snapshot.string("hud.theme", "local"), "compact");
    assert_eq!(snapshot.number("hud.theme", 9.0), 9.0);
    assert!(requests.try_recv().is_err(), "resolve/reads must never record exposure");
    let ticket = snapshot.exposure_ticket(EXPERIMENT).unwrap();
    let stale = ticket.clone();
    app
      .world_mut()
      .run_system_once(move |mut remote: IndigaugeRemoteConfig| assert!(remote.record_exposure(ticket.clone())))
      .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      app.update();
      if let Some(result) = app
        .world_mut()
        .run_system_once(|mut remote: IndigaugeRemoteConfig| remote.take_exposure_result())
        .unwrap()
      {
        assert_eq!(result, Ok(ExposureOutcome::Recorded));
        break;
      }
      assert!(Instant::now() < deadline);
      thread::sleep(Duration::from_millis(10));
    }
    let request = requests.recv_timeout(Duration::from_secs(1)).unwrap();
    assert!(request.contains(EXPERIMENT));
    assert!(request.contains("\"variant\":\"treatment\""));

    // Respect core minimum refresh interval and exercise cancellation mid-flight.
    thread::sleep(Duration::from_millis(2100));
    app
      .world_mut()
      .run_system_once(|mut remote: IndigaugeRemoteConfig| assert!(remote.refresh()))
      .unwrap();
    assert!(
      requests
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .starts_with("POST /v1/remote-config/resolve ")
    );
    app.insert_resource(IndigaugeConsentState {
      choice: IndigaugeConsentChoice::Declined,
      persist_to_disk: false,
    });
    app.update();
    release.send(()).unwrap();
    app.update();
    assert!(!snapshot.boolean("tutorial.enabled", false), "old snapshot must be revoked");
    app
      .world_mut()
      .run_system_once(move |mut remote: IndigaugeRemoteConfig| {
        assert!(!remote.refresh());
        assert!(!remote.record_exposure(stale.clone()));
        assert_eq!(remote.snapshot().revision(), None);
        assert!(remote.take_refresh_result().is_none());
      })
      .unwrap();
    assert!(!app.world().contains_resource::<SessionApiKey>());
    server.join().unwrap();
    clear_session_start_instant();
    set_telemetry_consent(false);
  }
}
