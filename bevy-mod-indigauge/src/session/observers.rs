use std::time::Instant;

use bevy::{prelude::*, state::state::FreelyMutableState};

use bevy::log::{error, info, warn};
use indigauge_core::http::decode_api_response;
use indigauge_core::types::{
  ApiResponse, IndigaugeConfig, IndigaugeLogLevel, StartSessionPayload, StartSessionResponse,
};

use crate::{
  config::IndigaugeConfigResource,
  config::IndigaugeModeResource,
  http_runtime::{ReqwestErrorEvent, ReqwestResponseEvent},
  prelude::*,
  session::resources::{SessionApiKey, SessionStartAttempt},
  utils::IndigaugeContext,
};

#[cfg(feature = "consent")]
use crate::consent::resources::IndigaugeConsentChoice;
use indigauge_core::state::{
  consent_generation, get_active_session_start_instant, get_global_tx, session_generation, set_session_start_instant,
};

/// Returns an observer that advances a Bevy state when session init completes.
pub fn switch_state_after_session_init<S>(state: S) -> impl FnMut(On<IndigaugeInitDoneEvent>, ResMut<NextState<S>>)
where
  S: FreelyMutableState + Copy,
{
  move |_trigger, mut next_state| {
    next_state.set(state);
  }
}

/// Observer that handles [`StartSessionEvent`] and triggers session startup flow.
pub fn observe_start_session_event(
  event: On<StartSessionEvent>,
  #[allow(unused_mut)] mut ig: IndigaugeContext,
  mut cmd: Commands,
  mut attempt: ResMut<SessionStartAttempt>,
  #[cfg(feature = "consent")] consent_state: Res<crate::consent::resources::IndigaugeConsentState>,
) {
  let epochs = (session_generation(), consent_generation());
  if !attempt.is_current(epochs) || !matches!(**ig.mode, IndigaugeMode::Live) {
    attempt.cancel(&mut cmd);
  }
  if get_active_session_start_instant().is_some() || attempt.pending() {
    if **ig.log_level <= IndigaugeLogLevel::Warn {
      warn!("Session already started");
    }
    cmd.trigger(IndigaugeInitDoneEvent::Skipped("Session already started".to_string()));
    return;
  }

  if get_global_tx().is_none() {
    cmd.trigger(IndigaugeInitDoneEvent::UnexpectedFailure("Global transaction not initialized".to_string()));
    return;
  }

  #[cfg(feature = "consent")]
  if consent_state.choice != IndigaugeConsentChoice::Accepted {
    cmd.trigger(IndigaugeInitDoneEvent::Skipped("Session blocked: explicit player consent is required".to_string()));
    return;
  }

  match **ig.mode {
    IndigaugeMode::Dev => {
      let dev_response = StartSessionResponse::dev();
      start_session(&mut cmd, dev_response, &ig.log_level, &ig.mode, &ig.config);
      return;
    },
    IndigaugeMode::Disabled => {
      cmd.trigger(IndigaugeInitDoneEvent::Skipped("Indigauge disabled".to_string()));
      return;
    },
    _ => {},
  }

  #[cfg(not(target_family = "wasm"))]
  let player_id = Some(ig.get_or_init_player_id());

  #[cfg(target_family = "wasm")]
  let player_id = None::<String>;

  let event = event.event();

  let payload = StartSessionPayload {
    client_version: ig.config.game_version(),
    sdk_version: concat!("bevy:", env!("CARGO_PKG_VERSION")),
    player_id: player_id.as_ref(),
    platform: event.platform.as_ref(),
  };

  match ig.runtime_client().start_session(&payload) {
    Ok(reqwest_client) => {
      let request = ig
        .reqwest_client
        .send(reqwest_client)
        .on_response(on_start_session_response)
        .on_error(on_start_session_error);
      attempt.set(request.id(), epochs);
    },
    Err(err) => {
      error!("Failed to create session post client: {}", err);
      cmd.trigger(IndigaugeInitDoneEvent::Failure("Failed to create session post client".to_string()));
    },
  }
}

/// Handles successful HTTP responses from session start requests.
pub fn on_start_session_response(
  trigger: On<ReqwestResponseEvent>,
  mut commands: Commands,
  ig_config: Res<IndigaugeConfigResource>,
  log_level: Res<IndigaugeLogLevelResource>,
  mode: Res<IndigaugeModeResource>,
  mut attempt: ResMut<SessionStartAttempt>,
  #[cfg(feature = "consent")] consent_state: Res<crate::consent::resources::IndigaugeConsentState>,
) {
  let Some(epochs) = attempt.take_for(trigger.event().entity) else {
    return;
  };
  let valid_attempt = epochs == (session_generation(), consent_generation()) && matches!(**mode, IndigaugeMode::Live);
  #[cfg(feature = "consent")]
  let valid_attempt = valid_attempt && consent_state.is_accepted();
  if !valid_attempt {
    commands.trigger(IndigaugeInitDoneEvent::Skipped("Session or consent changed while starting".to_string()));
    return;
  }
  let Ok(response) = decode_api_response::<StartSessionResponse>(trigger.event().body()) else {
    if **log_level <= IndigaugeLogLevel::Error {
      error!("Failed to deserialize response");
    }
    commands.trigger(IndigaugeInitDoneEvent::UnexpectedFailure("Failed to deserialize response".to_string()));
    return;
  };

  match response {
    ApiResponse::Ok(response) => {
      start_session(&mut commands, response, &log_level, &mode, &ig_config);
    },
    ApiResponse::Err(error_body) => {
      if **log_level <= IndigaugeLogLevel::Error {
        error!(message = "Failed to start session", error_code = error_body.code, error_message = error_body.message);
      }
      commands.trigger(IndigaugeInitDoneEvent::Failure("Failed to start session".to_string()));
    },
  }
}

/// Handles transport-level errors from session start requests.
pub fn on_start_session_error(
  trigger: On<ReqwestErrorEvent>,
  mut attempt: ResMut<SessionStartAttempt>,
  mut commands: Commands,
  log_level: Res<IndigaugeLogLevelResource>,
) {
  let Some(epochs) = attempt.take_for(trigger.event().entity) else {
    return;
  };
  if epochs != (session_generation(), consent_generation()) {
    commands.trigger(IndigaugeInitDoneEvent::Skipped("Session or consent changed while starting".to_string()));
    return;
  }
  if **log_level <= IndigaugeLogLevel::Error {
    error!(message = "Create session post request failed", error = %trigger.event().error);
  }
  commands.trigger(IndigaugeInitDoneEvent::Failure("Create session post request failed".to_string()));
}

#[allow(unused_variables)]
fn start_session(
  commands: &mut Commands,
  response: StartSessionResponse,
  log_level: &IndigaugeLogLevelResource,
  mode: &IndigaugeMode,
  config: &IndigaugeConfig,
) {
  let start_instant = Instant::now();
  if let Err(set_start_instance_err) = set_session_start_instant(start_instant) {
    if **log_level <= IndigaugeLogLevel::Error {
      error!(message = "Failed to set session start instant", error = ?set_start_instance_err);
    }
    commands.trigger(IndigaugeInitDoneEvent::Failure("Failed to set session start instant".to_string()));
    return;
  }

  if **log_level <= IndigaugeLogLevel::Info {
    match *mode {
      IndigaugeMode::Live => {
        info!(message = "Indigauge session started");
      },
      IndigaugeMode::Dev => {
        info!(message = "DEVMODE: Indigauge session started");
      },
      IndigaugeMode::Disabled => {},
    }
  }

  let key = response.session_token.clone();

  #[cfg(feature = "panic_handler")]
  if matches!(*mode, IndigaugeMode::Live) {
    crate::session::utils::install_panic_handler(config.clone(), key.clone(), start_instant);
  }

  commands.insert_resource(SessionApiKey::new(key));
  commands.trigger(IndigaugeInitDoneEvent::Success);
}
