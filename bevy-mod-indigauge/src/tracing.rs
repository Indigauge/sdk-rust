use crate::config::IndigaugeLogLevelResource;
use bevy::log::Level;
use indigauge_core::state::enqueue;
use indigauge_core::tracing::IndigaugeSink;
use indigauge_core::types::IndigaugeLogLevel;
use std::sync::Arc;

pub use indigauge_core::tracing::IndigaugeLayer;

impl IndigaugeLogLevelResource {
  /// Returns a lowercase string representation of the configured log level.
  pub fn as_str(&self) -> &'static str {
    match **self {
      IndigaugeLogLevel::Debug => "debug",
      IndigaugeLogLevel::Info => "info",
      IndigaugeLogLevel::Warn => "warn",
      IndigaugeLogLevel::Error => "error",
      IndigaugeLogLevel::Silent => "silent",
    }
  }
}

impl From<&Level> for IndigaugeLogLevelResource {
  fn from(level: &Level) -> Self {
    match *level {
      Level::ERROR => IndigaugeLogLevelResource(IndigaugeLogLevel::Error),
      Level::WARN => IndigaugeLogLevelResource(IndigaugeLogLevel::Warn),
      Level::INFO => IndigaugeLogLevelResource(IndigaugeLogLevel::Info),
      Level::DEBUG => IndigaugeLogLevelResource(IndigaugeLogLevel::Debug),
      Level::TRACE => IndigaugeLogLevelResource(IndigaugeLogLevel::Silent),
    }
  }
}

struct EnqueueSink;

impl IndigaugeSink for EnqueueSink {
  fn log(
    &self,
    level: &'static str,
    event_type: &str,
    metadata: Option<serde_json::Value>,
    file: &'static str,
    line: u32,
    module: &'static str,
  ) {
    enqueue(level, event_type, metadata, file, line, module);
  }
}

/// Builds a default tracing layer that forwards events into the SDK queue.
pub fn default_bevy_indigauge_layer() -> IndigaugeLayer {
  // Start from core layer and keep existing defaults (filters and levels) while logging via enqueue.
  IndigaugeLayer::new_with_sink(Arc::new(EnqueueSink))
}
