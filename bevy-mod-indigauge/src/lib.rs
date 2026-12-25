#![doc = include_str!("../README.md")]

pub(crate) mod utils;

pub(crate) mod config;
#[cfg(feature = "consent")]
pub(crate) mod consent;
pub(crate) mod event;
pub(crate) mod http_runtime;

#[cfg(feature = "feedback")]
pub(crate) mod feedback;

pub mod plugin;
pub mod remote_config;
pub(crate) mod session;

#[cfg(feature = "tracing")]
pub mod tracing;

pub mod prelude {
  pub use indigauge_core::prelude::{
    IndigaugeLogLevel, IndigaugeMode, enqueue_ig_event, ig_debug, ig_debug_once, ig_error, ig_error_once, ig_event,
    ig_event_once, ig_info, ig_info_once, ig_trace, ig_trace_once, ig_warn, ig_warn_once,
    validate_event_type_compile_time,
  };

  #[deprecated(note = "Use IndigaugeLogLevelResource instead")]
  pub use crate::config::IndigaugeLogLevelResource as BevyIndigaugeLogLevel;
  #[deprecated(note = "Use IndigaugeModeResource instead")]
  pub use crate::config::IndigaugeModeResource as BevyIndigaugeMode;
  pub use crate::config::{IndigaugeLogLevelResource, IndigaugeModeResource};
  pub use indigauge_core::state::enqueue;

  #[cfg(feature = "consent")]
  pub use crate::consent::events::IndigaugeConsentSelectedEvent;
  #[cfg(feature = "consent")]
  pub use crate::consent::resources::{IndigaugeConsentChoice, IndigaugeConsentState};
  #[cfg(feature = "feedback")]
  pub use crate::feedback::observers::{switch_state_on_feedback_despawn, switch_state_on_feedback_spawn};
  #[cfg(feature = "feedback")]
  pub use crate::feedback::{
    resources::{FeedbackKeyCodeToggle, FeedbackPanelProps, FeedbackPanelStyles},
    types::{FeedbackCategory, FeedbackSpawnPosition},
  };
  pub use crate::plugin::IndigaugePlugin;
  pub use crate::remote_config::{
    IndigaugeRemoteConfig, IndigaugeRemoteConfigLoadedEvent, load_remote_config, switch_state_after_remote_config_load,
  };
  pub use crate::session::observers::switch_state_after_session_init;
  pub use crate::session::systems::{end_session, start_default_session};
  pub use crate::session::{
    events::{IndigaugeInitDoneEvent, StartSessionEvent},
    resources::EmptySessionMeta,
  };
  pub use indigauge_core::remote_config::{ExposureOutcome, ExposureTicket, RemoteConfigError, RemoteConfigSnapshot};

  #[cfg(feature = "consent")]
  pub use crate::consent::resources::{ConsentModalProps, ConsentModalSpawnPosition, ConsentModalStyles};
}
