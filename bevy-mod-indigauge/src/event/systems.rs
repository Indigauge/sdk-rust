use bevy::prelude::*;
use indigauge_core::types::IndigaugeLogLevel;

use crate::{
  config::IndigaugeLogLevelResource,
  event::resources::{BufferedEvents, EventQueueReceiver},
  session::resources::SessionApiKey,
  utils::IndigaugeContext,
};
use bevy::log::error;

/// Flushes buffered events immediately when batch size threshold is reached.
pub fn maybe_flush_events(mut ig: IndigaugeContext, session_key: Option<Res<SessionApiKey>>) {
  if let Some(key) = session_key
    && ig.buffered_events.events.len() >= ig.config.batch_size()
  {
    ig.flush_events(&key);
  }
}

/// Periodic flush system that falls back to heartbeat when no events are pending.
pub fn flush_events(mut ig: IndigaugeContext, session_key: Option<Res<SessionApiKey>>) {
  if let Some(key) = session_key
    && ig.flush_events(&key) == 0
  {
    ig.send_heartbeat(&key);
  }
}

/// Moves events from the queue receiver into the in-memory batch buffer.
pub fn handle_queued_events(
  receiver: Res<EventQueueReceiver>,
  mut buffered_events: ResMut<BufferedEvents>,
  log_level: Res<IndigaugeLogLevelResource>,
) {
  for event in receiver.try_iter() {
    match event.validate() {
      Ok(_) => {
        buffered_events.events.push(event);
      },
      Err(error) => {
        if **log_level <= IndigaugeLogLevel::Error {
          error!(message = "Invalid event", ?error);
        }
      },
    }
  }
}
