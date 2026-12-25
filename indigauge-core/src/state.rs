use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use std::{collections::VecDeque, sync::Mutex};

use crossbeam_channel::{Receiver, Sender, bounded};
use indigauge_types::prelude::{EventPayload, EventPayloadCtx};

use crate::event::{QueuedEvent, set_event_dispatcher};

pub(crate) static GLOBAL_TX: OnceLock<Sender<QueuedEvent>> = OnceLock::new();
static SESSION_START_INSTANT: Mutex<Option<Instant>> = Mutex::new(None);
static FIRST_SESSION_START_INSTANT: OnceLock<Instant> = OnceLock::new();
static SESSION_GENERATION: AtomicU64 = AtomicU64::new(0);
pub(crate) static PENDING_EVENTS: OnceLock<Mutex<VecDeque<QueuedEvent>>> = OnceLock::new();
static CONSENT_GENERATION: AtomicU64 = AtomicU64::new(0);

fn pending_events_lock() -> &'static Mutex<VecDeque<QueuedEvent>> {
  PENDING_EVENTS.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Tracks an enqueued event as pending delivery.
pub fn track_pending_event(event: QueuedEvent) {
  let mut pending = pending_events_lock()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  pending.push_back(event);
}

/// Clears up to `count` pending events from the front of the queue.
pub fn clear_pending_event_count(count: usize) {
  let mut pending = pending_events_lock()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  for _ in 0..count.min(pending.len()) {
    let _ = pending.pop_front();
  }
}

/// Drains and returns all currently tracked pending events.
pub fn drain_pending_events() -> Vec<QueuedEvent> {
  let mut pending = pending_events_lock()
    .lock()
    .unwrap_or_else(|poisoned| poisoned.into_inner());
  pending.drain(..).collect()
}

/// Initializes the Indigauge core state with a bounded channel.
/// Returns the receiver for processing queued events if initialization is successful.
pub fn init(max_queue: usize) -> Option<Receiver<QueuedEvent>> {
  if GLOBAL_TX.get().is_some() {
    return None;
  }

  let (tx, rx) = bounded(max_queue);
  if GLOBAL_TX.set(tx).is_ok() {
    set_event_dispatcher(enqueue);
    Some(rx)
  } else {
    None
  }
}

pub fn set_global_tx(tx: Sender<QueuedEvent>) -> Result<(), Sender<QueuedEvent>> {
  GLOBAL_TX.set(tx)
}

pub fn get_global_tx() -> Option<&'static Sender<QueuedEvent>> {
  GLOBAL_TX.get()
}

pub fn set_session_start_instant(instant: Instant) -> Result<(), Instant> {
  let mut active = SESSION_START_INSTANT.lock().unwrap_or_else(|p| p.into_inner());
  if active.is_some() {
    return Err(instant);
  }
  let _ = FIRST_SESSION_START_INSTANT.set(instant);
  *active = Some(instant);
  SESSION_GENERATION.fetch_add(1, Ordering::Release);
  Ok(())
}
/// Legacy first-ever session timestamp. This reference intentionally stays
/// unchanged when the session ends or a later session starts.
#[deprecated(note = "Use get_active_session_start_instant for the current session")]
pub fn get_session_start_instant() -> Option<&'static Instant> {
  FIRST_SESSION_START_INSTANT.get()
}

/// Timestamp of the currently active session, or None when no session is active.
pub fn get_active_session_start_instant() -> Option<Instant> {
  *SESSION_START_INSTANT.lock().unwrap_or_else(|p| p.into_inner())
}
/// Invalidates an ended or cancelled session, including in-flight session starts.
pub fn clear_session_start_instant() {
  let mut active = SESSION_START_INSTANT.lock().unwrap_or_else(|p| p.into_inner());
  *active = None;
  SESSION_GENERATION.fetch_add(1, Ordering::AcqRel);
}

/// Monotonic lifecycle generation, initially zero. Changes on start and clear.
pub fn session_generation() -> u64 {
  SESSION_GENERATION.load(Ordering::Acquire)
}

/// Sets whether telemetry may be enqueued and transmitted.
pub fn set_telemetry_consent(consented: bool) {
  let _ = CONSENT_GENERATION.fetch_update(Ordering::AcqRel, Ordering::Acquire, |old| {
    if old & 1 == u64::from(consented) {
      None
    } else {
      Some(old.wrapping_add(1))
    }
  });
}

/// Returns true if telemetry consent is currently granted.
pub fn telemetry_consent_granted() -> bool {
  CONSENT_GENERATION.load(Ordering::Acquire) & 1 != 0
}

#[inline]
/// Queues a validated event in the global sender if a session is active.
pub fn enqueue(
  level: &'static str,
  event_type: &str,
  metadata: Option<serde_json::Value>,
  file: &'static str,
  line: u32,
  module: &'static str,
) -> bool {
  if !telemetry_consent_granted() {
    return false;
  }

  let tx = match GLOBAL_TX.get() {
    Some(tx) => tx,
    None => return false,
  };

  let active = SESSION_START_INSTANT.lock().unwrap_or_else(|p| p.into_inner());
  if let Some(start_instant) = *active {
    let elapsed_ms = Instant::now().duration_since(start_instant).as_millis();
    let module = if module.is_empty() { None } else { Some(module) };

    let context = matches!(level, "warn" | "error").then(|| EventPayloadCtx {
      file: file.to_string(),
      line,
      module,
    });

    let payload = EventPayload::new(event_type, level, metadata, elapsed_ms).with_context(context);

    let queued_event = QueuedEvent::new(payload);
    let sent = tx.try_send(queued_event.clone()).is_ok();
    if sent {
      track_pending_event(queued_event);
    }
    sent
  } else {
    false
  }
}

/// Changes on every consent transition, including revoke and reaccept.
pub fn consent_generation() -> u64 {
  CONSENT_GENERATION.load(Ordering::Acquire)
}
