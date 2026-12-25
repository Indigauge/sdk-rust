use crate::state::{consent_generation, telemetry_consent_granted};
use indigauge_types::prelude::{
  DEV_SESSION_TOKEN, ExperimentAssignment, ExperimentExposure, ExperimentExposureResponse, IndigaugeConfig,
  RemoteConfigResolution,
};
use reqwest::{Client, StatusCode};
use serde::de::DeserializeOwned;
use std::{
  collections::HashSet,
  fmt,
  sync::{Arc, Mutex, MutexGuard, Weak},
  time::{Duration, Instant},
};

const MIN_REFRESH: Duration = Duration::from_secs(2);
const MAX_BODY: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteConfigError {
  Unavailable,
  Busy,
  Backoff,
  Stale,
  Http(u16),
  Transport,
  InvalidResponse,
}

impl fmt::Display for RemoteConfigError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "remote config: {:?}", self)
  }
}
impl std::error::Error for RemoteConfigError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExposureOutcome {
  Recorded,
  AlreadyRecorded,
}

#[derive(Default)]
struct State {
  token: Option<String>,
  denied: bool,
  consent: u64,
  scope: u64,
  snapshot: Option<Arc<RemoteConfigResolution>>,
  busy: bool,
  next_refresh: Option<Instant>,
  retry_after: Option<Instant>,
  failures: u32,
  exposed: HashSet<String>,
}

impl State {
  fn reset(&mut self, token: Option<String>, consent: u64) {
    let scope = self.scope.wrapping_add(1);
    *self = Self {
      scope,
      token,
      consent,
      ..Self::default()
    };
  }
  fn valid(&self) -> bool {
    !self.denied && self.token.is_some() && telemetry_consent_granted() && self.consent == consent_generation()
  }
  fn reconcile(&mut self) {
    if self.consent != consent_generation() || (!telemetry_consent_granted() && self.token.is_some()) {
      self.reset(None, consent_generation());
    }
  }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
  state.lock().unwrap_or_else(|e| e.into_inner())
}

/// A read-only configuration view. Captured views become unavailable after replacement,
/// consent withdrawal, or session change. Bundled defaults are then returned.
#[derive(Clone, Default)]
pub struct RemoteConfigSnapshot {
  owner: Weak<Mutex<State>>,
  data: Option<Arc<RemoteConfigResolution>>,
  scope: u64,
}

impl RemoteConfigSnapshot {
  fn read<T>(&self, read: impl FnOnce(&RemoteConfigResolution) -> T) -> Option<T> {
    let owner = self.owner.upgrade()?;
    let state = lock(&owner);
    let data = self.data.as_ref()?;
    if !state.valid()
      || state.scope != self.scope
      || !state
        .snapshot
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, data))
    {
      return None;
    }
    Some(read(data))
  }
  pub fn revision(&self) -> Option<u64> {
    self.read(|s| s.revision)
  }
  pub fn boolean(&self, key: &str, default: bool) -> bool {
    self
      .read(|s| s.values.get(key).and_then(|v| v.as_bool()))
      .flatten()
      .unwrap_or(default)
  }
  pub fn number(&self, key: &str, default: f64) -> f64 {
    self
      .read(|s| s.values.get(key).and_then(|v| v.as_f64()))
      .flatten()
      .unwrap_or(default)
  }
  pub fn string(&self, key: &str, default: &str) -> String {
    self
      .read(|s| s.values.get(key).and_then(|v| v.as_str()).map(str::to_owned))
      .flatten()
      .unwrap_or_else(|| default.to_owned())
  }
  pub fn json<T: DeserializeOwned>(&self, key: &str, default: T) -> T {
    self
      .read(|s| s.values.get(key).cloned())
      .flatten()
      .and_then(|v| serde_json::from_value(v).ok())
      .unwrap_or(default)
  }
  pub fn assignments(&self) -> Vec<ExperimentAssignment> {
    self.read(|s| s.assignments.clone()).unwrap_or_default()
  }
  /// Capture before presenting an assigned variant. Recording this ticket never substitutes
  /// another assignment or revision after refresh.
  pub fn exposure_ticket(&self, experiment_id: &str) -> Option<ExposureTicket> {
    let claim = self
      .read(|s| {
        s.assignments
          .iter()
          .find(|a| a.experiment_id == experiment_id)
          .map(|a| ExperimentExposure {
            experiment_id: a.experiment_id.clone(),
            variant: a.variant,
            revision: s.revision,
          })
      })
      .flatten()?;
    Some(ExposureTicket {
      owner: self.owner.clone(),
      scope: self.scope,
      claim,
    })
  }
}

/// Opaque proof of the exact assignment returned in the current session.
#[derive(Clone)]
pub struct ExposureTicket {
  owner: Weak<Mutex<State>>,
  scope: u64,
  claim: ExperimentExposure,
}
impl ExposureTicket {
  pub fn experiment_id(&self) -> &str {
    &self.claim.experiment_id
  }
  pub fn variant(&self) -> indigauge_types::prelude::ExperimentVariant {
    self.claim.variant
  }
  pub fn revision(&self) -> u64 {
    self.claim.revision
  }
}

/// Cloneable client backed by a single session-scoped snapshot. Never persists remote values.
#[derive(Clone)]
pub struct RemoteConfigClient {
  state: Arc<Mutex<State>>,
  http: Option<Client>,
  config: IndigaugeConfig,
}

struct Operation {
  state: Arc<Mutex<State>>,
  scope: u64,
  token: String,
}
impl Drop for Operation {
  fn drop(&mut self) {
    let mut state = lock(&self.state);
    if state.scope == self.scope {
      state.busy = false;
    }
  }
}
impl Operation {
  fn valid(&self, state: &State) -> bool {
    state.valid() && state.scope == self.scope
  }
}

impl RemoteConfigClient {
  pub fn new(config: IndigaugeConfig) -> Self {
    #[cfg(not(target_family = "wasm"))]
    let http = Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .build()
      .ok();
    #[cfg(target_family = "wasm")]
    let http = Some(Client::new());
    Self {
      state: Arc::new(Mutex::new(State::default())),
      http,
      config,
    }
  }

  /// Bind only a token returned by a successful existing session start. Pass None on end,
  /// logout, identity change, or consent withdrawal. Never pass a game API key.
  pub fn sync_session(&self, token: Option<&str>) {
    let mut state = lock(&self.state);
    state.reconcile();
    let token = token.filter(|t| telemetry_consent_granted() && !t.is_empty() && *t != DEV_SESSION_TOKEN);
    let consent = consent_generation();
    if state.token.as_deref() != token || state.consent != consent {
      state.reset(token.map(str::to_owned), consent);
    }
  }

  pub fn snapshot(&self) -> RemoteConfigSnapshot {
    let mut state = lock(&self.state);
    state.reconcile();
    RemoteConfigSnapshot {
      owner: Arc::downgrade(&self.state),
      data: state.snapshot.clone(),
      scope: state.scope,
    }
  }

  fn begin(&self, ticket: Option<&ExposureTicket>) -> Result<Operation, RemoteConfigError> {
    let mut state = lock(&self.state);
    state.reconcile();
    if !state.valid() {
      return Err(RemoteConfigError::Unavailable);
    }
    if let Some(ticket) = ticket
      && (!ticket.owner.ptr_eq(&Arc::downgrade(&self.state))
        || ticket.scope != state.scope
        || !state.snapshot.as_ref().is_some_and(|s| {
          s.revision == ticket.claim.revision
            && s
              .assignments
              .iter()
              .any(|a| a.experiment_id == ticket.claim.experiment_id && a.variant == ticket.claim.variant)
        }))
    {
      return Err(RemoteConfigError::Stale);
    }
    if state.busy {
      return Err(RemoteConfigError::Busy);
    }
    let now = Instant::now();
    if state.retry_after.is_some_and(|at| at > now)
      || (ticket.is_none() && state.next_refresh.is_some_and(|at| at > now))
    {
      return Err(RemoteConfigError::Backoff);
    }
    state.busy = true;
    Ok(Operation {
      state: self.state.clone(),
      scope: state.scope,
      token: state.token.clone().ok_or(RemoteConfigError::Unavailable)?,
    })
  }

  async fn send<T: DeserializeOwned>(
    &self,
    op: &Operation,
    path: &str,
    payload: Option<&ExperimentExposure>,
  ) -> Result<T, RemoteConfigError> {
    if !op.valid(&lock(&self.state)) {
      return Err(RemoteConfigError::Unavailable);
    }
    let mut key = reqwest::header::HeaderValue::from_str(&op.token).map_err(|_| RemoteConfigError::Unavailable)?;
    key.set_sensitive(true);
    let mut request = self
      .http
      .as_ref()
      .ok_or(RemoteConfigError::Transport)?
      .post(self.config.api_url(path))
      .header("X-Indigauge-Key", key)
      .header("X-Indigauge-User-Consent", "true")
      .timeout(self.config.request_timeout());
    if let Some(payload) = payload {
      request = request.json(payload);
    }
    let response = request.send().await.map_err(|_| RemoteConfigError::Transport)?;
    let status = response.status();
    if status != StatusCode::OK {
      if status == StatusCode::TOO_MANY_REQUESTS {
        let seconds = response
          .headers()
          .get("Retry-After")
          .and_then(|v| v.to_str().ok())
          .and_then(|v| v.parse::<u64>().ok())
          .unwrap_or(30)
          .clamp(1, 3600);
        let mut state = lock(&self.state);
        if op.valid(&state) {
          state.retry_after = Some(Instant::now() + Duration::from_secs(seconds));
        }
      }
      return Err(RemoteConfigError::Http(status.as_u16()));
    }
    if response.content_length().is_some_and(|len| len > MAX_BODY as u64) {
      return Err(RemoteConfigError::InvalidResponse);
    }
    #[cfg(not(target_family = "wasm"))]
    let body = {
      let mut response = response;
      let mut bytes = Vec::new();
      while let Some(chunk) = response.chunk().await.map_err(|_| RemoteConfigError::Transport)? {
        if chunk.len() > MAX_BODY.saturating_sub(bytes.len()) {
          return Err(RemoteConfigError::InvalidResponse);
        }
        if !op.valid(&lock(&self.state)) {
          return Err(RemoteConfigError::Unavailable);
        }
        bytes.extend_from_slice(&chunk);
      }
      bytes
    };
    #[cfg(target_family = "wasm")]
    let body = response.bytes().await.map_err(|_| RemoteConfigError::Transport)?;
    if body.len() > MAX_BODY {
      return Err(RemoteConfigError::InvalidResponse);
    }
    serde_json::from_slice(&body).map_err(|_| RemoteConfigError::InvalidResponse)
  }

  fn failure(state: &mut State, error: RemoteConfigError) {
    state.snapshot = None;
    state.failures = state.failures.saturating_add(1);
    match error {
      RemoteConfigError::Http(401 | 403) => {
        state.denied = true;
      },
      RemoteConfigError::Http(409) => {
        state.next_refresh = None;
      },
      _ => {
        let delay = Duration::from_secs(2_u64.pow(state.failures.min(6)));
        let at = Instant::now() + delay;
        state.retry_after = Some(state.retry_after.map_or(at, |old| old.max(at)));
      },
    }
  }

  /// Explicitly refresh, applying the complete successful response atomically.
  pub fn refresh(&self) -> impl std::future::Future<Output = Result<RemoteConfigSnapshot, RemoteConfigError>> + use<> {
    let client = self.clone();
    let operation = self.begin(None);
    async move {
      let op = operation?;
      client.resolve(&op).await
    }
  }

  async fn resolve(&self, op: &Operation) -> Result<RemoteConfigSnapshot, RemoteConfigError> {
    let result: Result<RemoteConfigResolution, _> = self.send(op, "remote-config/resolve", None).await;
    let mut state = lock(&self.state);
    if !op.valid(&state) {
      return Err(RemoteConfigError::Unavailable);
    }
    match result {
      Ok(data)
        if data.values.len() <= 256
          && data.assignments.len() <= 100
          && data
            .assignments
            .iter()
            .map(|a| &a.experiment_id)
            .collect::<HashSet<_>>()
            .len()
            == data.assignments.len() =>
      {
        let data = Arc::new(data);
        state.snapshot = Some(data.clone());
        state.next_refresh = Some(Instant::now() + MIN_REFRESH);
        state.retry_after = None;
        state.failures = 0;
        Ok(RemoteConfigSnapshot {
          owner: Arc::downgrade(&self.state),
          data: Some(data),
          scope: state.scope,
        })
      },
      result => {
        let error = result.err().unwrap_or(RemoteConfigError::InvalidResponse);
        Self::failure(&mut state, error);
        Err(error)
      },
    }
  }

  /// Records only the explicitly supplied previously captured assignment. A 409 refreshes
  /// the snapshot, but returns Stale; the old claim is never rewritten or resent.
  pub async fn record_exposure(&self, ticket: ExposureTicket) -> Result<ExposureOutcome, RemoteConfigError> {
    let op = self.begin(Some(&ticket))?;
    {
      let state = lock(&self.state);
      if state.exposed.contains(&ticket.claim.experiment_id) {
        return Ok(ExposureOutcome::AlreadyRecorded);
      }
    }
    let result: Result<ExperimentExposureResponse, _> =
      self.send(&op, "remote-config/exposure", Some(&ticket.claim)).await;
    let error = {
      let mut state = lock(&self.state);
      if !op.valid(&state) {
        return Err(RemoteConfigError::Unavailable);
      }
      match result {
        Ok(response) => {
          state.exposed.insert(ticket.claim.experiment_id.clone());
          return Ok(if response.recorded {
            ExposureOutcome::Recorded
          } else {
            ExposureOutcome::AlreadyRecorded
          });
        },
        Err(error) => {
          Self::failure(&mut state, error);
          error
        },
      }
    };
    if error == RemoteConfigError::Http(409) {
      let _ = self.resolve(&op).await;
      Err(RemoteConfigError::Stale)
    } else {
      Err(error)
    }
  }
}
