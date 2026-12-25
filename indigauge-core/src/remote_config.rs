use crate::{
  http::SdkHttpClient,
  state::{consent_generation, telemetry_consent_granted},
};
use indigauge_types::prelude::{
  DEV_SESSION_TOKEN, ExperimentAssignment, ExperimentExposure, ExperimentExposureResponse, IndigaugeConfig,
  RemoteConfigResolution,
};
use reqwest::Client;
use serde::de::DeserializeOwned;
use std::{
  fmt,
  sync::{Arc, Mutex, MutexGuard, Weak},
  time::{Duration, Instant},
};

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
  consent: u64,
  scope: u64,
  snapshot: Option<Arc<RemoteConfigResolution>>,
  pending: Weak<()>,
  denied: bool,
  next_refresh: Option<Instant>,
  retry_after: Option<Instant>,
}
impl State {
  fn valid(&self) -> bool {
    self.token.is_some() && !self.denied && telemetry_consent_granted() && self.consent == consent_generation()
  }
  fn bind(&mut self, token: Option<&str>) -> bool {
    let consent = consent_generation();
    let token = token.filter(|t| telemetry_consent_granted() && !t.is_empty() && *t != DEV_SESSION_TOKEN);
    if self.consent == consent && self.token.as_deref() == token {
      return false;
    }
    *self = Self {
      token: token.map(str::to_owned),
      consent,
      scope: self.scope.wrapping_add(1),
      ..Self::default()
    };
    true
  }
  fn failure(&mut self, error: RemoteConfigError, retry_after: Option<Duration>) {
    self.snapshot = None;
    match error {
      RemoteConfigError::Http(401 | 403) => self.denied = true,
      RemoteConfigError::Http(409) => self.next_refresh = None,
      _ => {
        self.retry_after = Some(Instant::now() + retry_after.unwrap_or_default().max(Duration::from_secs(5)));
      },
    }
  }
}
fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
  state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Read-only view of the current response. Replacing or clearing the response
/// invalidates existing views and their tickets; getters then use bundled defaults.
#[derive(Clone, Default)]
pub struct RemoteConfigSnapshot {
  owner: Weak<Mutex<State>>,
  data: Weak<RemoteConfigResolution>,
}
impl RemoteConfigSnapshot {
  fn current(&self, state: &State) -> bool {
    state.valid()
      && state
        .snapshot
        .as_ref()
        .is_some_and(|data| self.data.ptr_eq(&Arc::downgrade(data)))
  }
  fn read<T>(&self, read: impl FnOnce(&RemoteConfigResolution) -> T) -> Option<T> {
    let owner = self.owner.upgrade()?;
    let state = lock(&owner);
    if !self.current(&state) {
      return None;
    }
    state.snapshot.as_ref().map(|s| read(s))
  }
  pub fn revision(&self) -> Option<u64> {
    self.read(|s| s.revision)
  }
  pub fn boolean(&self, key: &str, default: bool) -> bool {
    self.json(key, default)
  }
  pub fn number(&self, key: &str, default: f64) -> f64 {
    self.json(key, default)
  }
  pub fn string(&self, key: &str, default: &str) -> String {
    self.json(key, default.to_owned())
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
  /// Capture the exact assignment before presenting it; fetching never reports exposure.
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
      snapshot: self.clone(),
      claim,
    })
  }
}

#[derive(Clone)]
pub struct ExposureTicket {
  snapshot: RemoteConfigSnapshot,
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

/// Cloneable, session-scoped configuration client. Remote values are never persisted.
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
  _permit: Arc<()>,
}
impl Operation {
  fn checked(&self) -> Result<MutexGuard<'_, State>, RemoteConfigError> {
    let state = lock(&self.state);
    if state.valid() && state.scope == self.scope {
      Ok(state)
    } else {
      Err(RemoteConfigError::Unavailable)
    }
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
      state: Arc::default(),
      http,
      config,
    }
  }

  /// Bind the token returned by an existing successful session. Pass None on
  /// end, identity change, or consent withdrawal. Returns whether the scope changed.
  pub fn sync_session(&self, token: Option<&str>) -> bool {
    lock(&self.state).bind(token)
  }
  pub fn snapshot(&self) -> RemoteConfigSnapshot {
    let mut state = lock(&self.state);
    if !state.valid() {
      state.snapshot = None;
    }
    RemoteConfigSnapshot {
      owner: Arc::downgrade(&self.state),
      data: state.snapshot.as_ref().map(Arc::downgrade).unwrap_or_default(),
    }
  }

  fn begin(&self, ticket: Option<&ExposureTicket>) -> Result<Operation, RemoteConfigError> {
    let mut state = lock(&self.state);
    if !state.valid() {
      return Err(RemoteConfigError::Unavailable);
    }
    if let Some(ticket) = ticket
      && (!ticket.snapshot.owner.ptr_eq(&Arc::downgrade(&self.state)) || !ticket.snapshot.current(&state))
    {
      return Err(RemoteConfigError::Stale);
    }
    if state.pending.strong_count() > 0 {
      return Err(RemoteConfigError::Busy);
    }
    let now = Instant::now();
    if state.retry_after.is_some_and(|at| at > now)
      || (ticket.is_none() && state.next_refresh.is_some_and(|at| at > now))
    {
      return Err(RemoteConfigError::Backoff);
    }
    let permit = Arc::new(());
    state.pending = Arc::downgrade(&permit);
    Ok(Operation {
      state: self.state.clone(),
      scope: state.scope,
      token: state.token.clone().ok_or(RemoteConfigError::Unavailable)?,
      _permit: permit,
    })
  }

  async fn request<T: DeserializeOwned>(
    &self,
    op: &Operation,
    payload: Option<&ExperimentExposure>,
  ) -> Result<T, RemoteConfigError> {
    drop(op.checked()?);
    let mut retry_after = None;
    let result = async {
      let http = SdkHttpClient::new(self.http.as_ref().ok_or(RemoteConfigError::Transport)?, &self.config);
      let request = http
        .remote_config_request(&op.token, payload)
        .map_err(|_| RemoteConfigError::Transport)?;
      drop(op.checked()?);
      let response = http.send(request).await.map_err(|_| RemoteConfigError::Transport)?;
      if response.status.as_u16() != 200 {
        if response.status.as_u16() == 429 {
          retry_after = Some(Duration::from_secs(
            response
              .headers
              .get("Retry-After")
              .and_then(|v| v.to_str().ok())
              .and_then(|v| v.parse::<u64>().ok())
              .unwrap_or(30)
              .clamp(1, 3600),
          ));
        }
        return Err(RemoteConfigError::Http(response.status.as_u16()));
      }
      if response.body.len() > 512 * 1024 {
        return Err(RemoteConfigError::InvalidResponse);
      }
      response
        .deserialize_json()
        .map_err(|_| RemoteConfigError::InvalidResponse)
    }
    .await;
    let mut state = op.checked()?;
    if let Err(error) = result {
      state.failure(error, retry_after);
    }
    result
  }

  /// Explicit refresh, with a single atomic replacement of the current snapshot.
  pub fn refresh(&self) -> impl std::future::Future<Output = Result<RemoteConfigSnapshot, RemoteConfigError>> + use<> {
    let client = self.clone();
    let operation = self.begin(None);
    async move { client.resolve(&operation?).await }
  }
  async fn resolve(&self, op: &Operation) -> Result<RemoteConfigSnapshot, RemoteConfigError> {
    let data = Arc::new(self.request::<RemoteConfigResolution>(op, None).await?);
    let mut state = op.checked()?;
    state.snapshot = Some(data.clone());
    state.next_refresh = Some(Instant::now() + Duration::from_secs(2));
    state.retry_after = None;
    Ok(RemoteConfigSnapshot {
      owner: Arc::downgrade(&self.state),
      data: Arc::downgrade(&data),
    })
  }

  /// Report only an actually presented assignment. Server deduplication determines
  /// Recorded vs AlreadyRecorded. On 409 refresh, but never replay the claim.
  pub async fn record_exposure(&self, ticket: ExposureTicket) -> Result<ExposureOutcome, RemoteConfigError> {
    let op = self.begin(Some(&ticket))?;
    match self
      .request::<ExperimentExposureResponse>(&op, Some(&ticket.claim))
      .await
    {
      Ok(response) => Ok(if response.recorded {
        ExposureOutcome::Recorded
      } else {
        ExposureOutcome::AlreadyRecorded
      }),
      Err(RemoteConfigError::Http(409)) => {
        let _ = self.resolve(&op).await;
        Err(RemoteConfigError::Stale)
      },
      Err(error) => Err(error),
    }
  }
}
