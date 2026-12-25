use std::fmt::Debug;

use bytes::Bytes;
use indigauge_types::prelude::{
  ApiResponse, BatchEventPayload, EventPayload, ExperimentExposure, FeedbackPayload, IndigaugeConfig,
  IndigaugeLogLevel, StartSessionPayload,
};
#[cfg(not(target_family = "wasm"))]
use reqwest::blocking::{Client as BlockingClient, Request as BlockingRequest};
use reqwest::{Client, Method, Request, StatusCode, header::HeaderMap};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::state::telemetry_consent_granted;
use crate::utils::select;

const USER_CONSENT_HEADER_NAME: &str = "X-Indigauge-User-Consent";
const USER_CONSENT_HEADER_VALUE_ACCEPTED: &str = "yes";
const USER_CONSENT_HEADER_VALUE_DECLINED: &str = "no";

#[inline]
fn user_consent_header_value() -> &'static str {
  if telemetry_consent_granted() {
    USER_CONSENT_HEADER_VALUE_ACCEPTED
  } else {
    USER_CONSENT_HEADER_VALUE_DECLINED
  }
}

/// Errors that can occur when building SDK HTTP requests.
#[derive(Debug)]
pub enum SdkBuildError {
  Serialize(String),
  Http(reqwest::Error),
}

impl std::fmt::Display for SdkBuildError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      SdkBuildError::Serialize(err) => write!(f, "serialize error: {}", err),
      SdkBuildError::Http(err) => write!(f, "http error: {}", err),
    }
  }
}

impl std::error::Error for SdkBuildError {}

impl From<reqwest::Error> for SdkBuildError {
  fn from(value: reqwest::Error) -> Self {
    Self::Http(value)
  }
}

impl From<serde_json::Error> for SdkBuildError {
  fn from(value: serde_json::Error) -> Self {
    Self::Serialize(value.to_string())
  }
}

/// Lightweight HTTP builder for Indigauge SDK operations.
pub struct SdkHttpClient<'a> {
  client: &'a Client,
  config: &'a IndigaugeConfig,
}

/// Blocking HTTP builder for game loops and crash paths without async runtimes.
#[cfg(not(target_family = "wasm"))]
pub struct SdkBlockingHttpClient<'a> {
  client: &'a BlockingClient,
  config: &'a IndigaugeConfig,
}

/// Response payload returned by SDK send helpers.
pub struct SdkResponse {
  pub body: Bytes,
  pub status: StatusCode,
  pub headers: HeaderMap,
}

impl Debug for SdkResponse {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("SdkResponse")
      .field("status", &self.status)
      .field("headers", &self.headers)
      .finish()
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseDisposition {
  Success,
  Failure,
}

/// Classifies an HTTP status code into success/failure for observer handling.
pub fn classify_status(status: StatusCode) -> ResponseDisposition {
  select(ResponseDisposition::Success, ResponseDisposition::Failure, status.is_success())
}

/// Decides whether to log response outcome at current log level.
pub fn response_disposition_for_level(level: &IndigaugeLogLevel, status: StatusCode) -> Option<ResponseDisposition> {
  match classify_status(status) {
    ResponseDisposition::Success if level <= &IndigaugeLogLevel::Info => Some(ResponseDisposition::Success),
    ResponseDisposition::Failure if level <= &IndigaugeLogLevel::Error => Some(ResponseDisposition::Failure),
    _ => None,
  }
}

/// Returns true if a transport error should be logged for the given log level.
pub fn should_log_transport_error(level: &IndigaugeLogLevel) -> bool {
  level <= &IndigaugeLogLevel::Error
}

/// Decodes a UTF-8 response body.
pub fn decode_utf8_body(body: &[u8]) -> Result<&str, std::str::Utf8Error> {
  std::str::from_utf8(body)
}

/// Deserializes a JSON body into the requested type.
pub fn decode_json_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, serde_json::Error> {
  serde_json::from_slice(body)
}

/// Deserializes a response body into the common API envelope.
pub fn decode_api_response<T: DeserializeOwned>(body: &[u8]) -> Result<ApiResponse<T>, serde_json::Error> {
  decode_json_body(body)
}

impl SdkResponse {
  /// Returns the raw response body bytes.
  pub fn body(&self) -> &Bytes {
    &self.body
  }

  /// Attempts to view the body as UTF-8 text.
  pub fn as_str(&self) -> Result<&str, std::str::Utf8Error> {
    decode_utf8_body(&self.body)
  }

  /// Deserializes the body as JSON into the requested type.
  pub fn deserialize_json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
    decode_json_body(&self.body)
  }

  /// Returns the HTTP status code.
  pub fn status(&self) -> StatusCode {
    self.status
  }

  /// Returns the response headers.
  pub fn headers(&self) -> &HeaderMap {
    &self.headers
  }
}

impl<'a> SdkHttpClient<'a> {
  /// Creates a new request builder bound to a reqwest client and SDK config.
  pub fn new(client: &'a Client, config: &'a IndigaugeConfig) -> Self {
    Self { client, config }
  }

  /// Sends a built request and captures body, status, and headers.
  pub async fn send(&self, request: Request) -> Result<SdkResponse, reqwest::Error> {
    send_request(self.client, request).await
  }

  fn request_builder(&self, method: Method, path: &str, api_key: &str) -> reqwest::RequestBuilder {
    self
      .client
      .request(method, self.config.api_url(path))
      .timeout(self.config.request_timeout())
      .header("X-Indigauge-Key", api_key)
      .header(USER_CONSENT_HEADER_NAME, user_consent_header_value())
  }

  pub(crate) fn remote_config_request(
    &self,
    token: &str,
    exposure: Option<&ExperimentExposure>,
  ) -> Result<Request, SdkBuildError> {
    let mut request = self.request_builder(
      Method::POST,
      if exposure.is_some() {
        "remote-config/exposure"
      } else {
        "remote-config/resolve"
      },
      token,
    );
    if let Some(exposure) = exposure {
      request = request.json(exposure);
    }
    let mut request = request.build()?;
    if let Some(key) = request.headers_mut().get_mut("X-Indigauge-Key") {
      key.set_sensitive(true);
    }
    request
      .headers_mut()
      .insert(USER_CONSENT_HEADER_NAME, reqwest::header::HeaderValue::from_static("true"));
    Ok(request)
  }

  fn json_request<T: Serialize>(
    &self,
    method: Method,
    path: &str,
    api_key: &str,
    payload: &T,
  ) -> Result<Request, SdkBuildError> {
    let request = self
      .request_builder(method, path, api_key)
      .header("Content-Type", "application/json")
      .json(payload)
      .build()?;

    Ok(request)
  }

  /// Builds a request to start a session using the configured public key.
  pub fn start_session(&self, payload: &StartSessionPayload<'_>) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "sessions/start", self.config.public_key(), payload)
  }

  /// Builds a request to end an active session.
  pub fn end_session(&self, session_token: &str, reason: &str) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "sessions/end", session_token, &json!({ "reason": reason }))
  }

  /// Builds a heartbeat request for an active session.
  pub fn heartbeat(&self, session_token: &str) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "sessions/heartbeat", session_token, &json!({}))
  }

  /// Builds an event batch ingest request.
  pub fn event_batch(&self, session_token: &str, payload: &BatchEventPayload) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "events/batch", session_token, payload)
  }

  /// Builds a single event ingest request.
  pub fn event(&self, session_token: &str, payload: &EventPayload) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "events", session_token, payload)
  }

  /// Builds a metadata update request.
  pub fn update_metadata<T: Serialize>(&self, session_token: &str, metadata: &T) -> Result<Request, SdkBuildError> {
    let value = serde_json::to_value(metadata)?;
    self.update_metadata_value(session_token, &value)
  }

  /// Builds a metadata update request from a pre-serialized JSON value.
  pub fn update_metadata_value(&self, session_token: &str, metadata: &Value) -> Result<Request, SdkBuildError> {
    self.json_request(Method::PATCH, "sessions", session_token, metadata)
  }

  /// Builds a feedback submission request.
  pub fn feedback(&self, session_token: &str, payload: &FeedbackPayload<'_>) -> Result<Request, SdkBuildError> {
    self.json_request(Method::POST, "feedback", session_token, payload)
  }

  /// Builds a screenshot upload request for an existing feedback record.
  pub fn feedback_screenshot(
    &self,
    session_token: &str,
    feedback_id: &str,
    png_bytes: Vec<u8>,
  ) -> Result<Request, SdkBuildError> {
    let path = format!("feedback/{}/screenshot", feedback_id);
    let request = self
      .client
      .post(self.config.api_url(&path))
      .timeout(self.config.request_timeout())
      .header("Content-Type", "image/png")
      .header("X-Indigauge-Key", session_token)
      .header(USER_CONSENT_HEADER_NAME, user_consent_header_value())
      .body(png_bytes)
      .build()?;

    Ok(request)
  }
}

#[cfg(not(target_family = "wasm"))]
impl<'a> SdkBlockingHttpClient<'a> {
  /// Creates a blocking request builder bound to a reqwest blocking client and SDK config.
  pub fn new(client: &'a BlockingClient, config: &'a IndigaugeConfig) -> Self {
    Self { client, config }
  }

  /// Sends a built blocking request and captures body, status, and headers.
  pub fn send(&self, request: BlockingRequest) -> Result<SdkResponse, reqwest::Error> {
    send_request_blocking(self.client, request)
  }

  fn json_request<T: Serialize>(
    &self,
    method: Method,
    path: &str,
    api_key: &str,
    payload: &T,
  ) -> Result<BlockingRequest, SdkBuildError> {
    let request = self
      .client
      .request(method, self.config.api_url(path))
      .timeout(self.config.request_timeout())
      .header("Content-Type", "application/json")
      .header("X-Indigauge-Key", api_key)
      .header(USER_CONSENT_HEADER_NAME, user_consent_header_value())
      .json(payload)
      .build()?;

    Ok(request)
  }

  /// Builds a blocking request to start a session using the configured public key.
  pub fn start_session(&self, payload: &StartSessionPayload<'_>) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "sessions/start", self.config.public_key(), payload)
  }

  /// Builds a blocking request to end an active session.
  pub fn end_session(&self, session_token: &str, reason: &str) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "sessions/end", session_token, &json!({ "reason": reason }))
  }

  /// Builds a blocking heartbeat request for an active session.
  pub fn heartbeat(&self, session_token: &str) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "sessions/heartbeat", session_token, &json!({}))
  }

  /// Builds a blocking event batch ingest request.
  pub fn event_batch(
    &self,
    session_token: &str,
    payload: &BatchEventPayload,
  ) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "events/batch", session_token, payload)
  }

  /// Builds a blocking single event ingest request.
  pub fn event(&self, session_token: &str, payload: &EventPayload) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "events", session_token, payload)
  }

  /// Builds a blocking metadata update request.
  pub fn update_metadata<T: Serialize>(
    &self,
    session_token: &str,
    metadata: &T,
  ) -> Result<BlockingRequest, SdkBuildError> {
    let value = serde_json::to_value(metadata)?;
    self.update_metadata_value(session_token, &value)
  }

  /// Builds a blocking metadata update request from a pre-serialized JSON value.
  pub fn update_metadata_value(&self, session_token: &str, metadata: &Value) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::PATCH, "sessions", session_token, metadata)
  }

  /// Builds a blocking feedback submission request.
  pub fn feedback(&self, session_token: &str, payload: &FeedbackPayload<'_>) -> Result<BlockingRequest, SdkBuildError> {
    self.json_request(Method::POST, "feedback", session_token, payload)
  }

  /// Builds a blocking screenshot upload request for an existing feedback record.
  pub fn feedback_screenshot(
    &self,
    session_token: &str,
    feedback_id: &str,
    png_bytes: Vec<u8>,
  ) -> Result<BlockingRequest, SdkBuildError> {
    let path = format!("feedback/{}/screenshot", feedback_id);
    let request = self
      .client
      .post(self.config.api_url(&path))
      .timeout(self.config.request_timeout())
      .header("Content-Type", "image/png")
      .header("X-Indigauge-Key", session_token)
      .header(USER_CONSENT_HEADER_NAME, user_consent_header_value())
      .body(png_bytes)
      .build()?;

    Ok(request)
  }
}

/// Executes a request using the provided client and returns body + parts.
pub async fn send_request(client: &Client, request: Request) -> Result<SdkResponse, reqwest::Error> {
  let response = client.execute(request).await?;
  let status = response.status();
  let headers = response.headers().clone();
  let body = response.bytes().await?;
  Ok(SdkResponse { body, status, headers })
}
#[cfg(not(target_family = "wasm"))]
/// Executes a blocking request using the provided client and returns body + parts.
pub fn send_request_blocking(client: &BlockingClient, request: BlockingRequest) -> Result<SdkResponse, reqwest::Error> {
  let response = client.execute(request)?;
  let status = response.status();
  let headers = response.headers().clone();
  let body = response.bytes()?;
  Ok(SdkResponse { body, status, headers })
}

#[cfg(not(target_family = "wasm"))]
/// Loads or creates a stable per-player id in platform preference storage.
pub fn get_or_init_player_id(game_name: &str) -> String {
  use std::fs;
  use uuid::Uuid;

  let game_folder_path = dirs::preference_dir().map(|dir| dir.join(game_name));

  if let Some(game_folder_path) = game_folder_path {
    let player_id_file_path = game_folder_path.join("player_id.txt");

    if let Ok(player_id) = fs::read_to_string(&player_id_file_path) {
      player_id
    } else {
      let new_player_id = Uuid::new_v4().to_string();
      let _ = fs::create_dir_all(&game_folder_path);
      let _ = fs::write(&player_id_file_path, &new_player_id);
      new_player_id
    }
  } else {
    Uuid::new_v4().to_string()
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Mutex, OnceLock};

  use super::*;
  use crate::state::set_telemetry_consent;

  fn consent_test_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
  }

  #[test]
  fn async_requests_include_yes_when_consent_granted() {
    let _lock = consent_test_lock()
      .lock()
      .expect("consent test lock should not be poisoned");
    let config = IndigaugeConfig::new("test-game", "public-key", "1.0.0");
    let client = Client::new();
    let http = SdkHttpClient::new(&client, &config);
    set_telemetry_consent(true);

    let heartbeat = http.heartbeat("session-token").expect("heartbeat request should build");
    assert_eq!(heartbeat.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_ACCEPTED);

    let screenshot = http
      .feedback_screenshot("session-token", "feedback-id", vec![0x89, 0x50, 0x4E, 0x47])
      .expect("screenshot request should build");
    assert_eq!(screenshot.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_ACCEPTED);
  }

  #[test]
  fn async_requests_include_no_when_consent_not_granted() {
    let _lock = consent_test_lock()
      .lock()
      .expect("consent test lock should not be poisoned");
    let config = IndigaugeConfig::new("test-game", "public-key", "1.0.0");
    let client = Client::new();
    let http = SdkHttpClient::new(&client, &config);
    set_telemetry_consent(false);

    let heartbeat = http.heartbeat("session-token").expect("heartbeat request should build");
    assert_eq!(heartbeat.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_DECLINED);

    let screenshot = http
      .feedback_screenshot("session-token", "feedback-id", vec![0x89, 0x50, 0x4E, 0x47])
      .expect("screenshot request should build");
    assert_eq!(screenshot.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_DECLINED);
  }

  #[cfg(not(target_family = "wasm"))]
  #[test]
  fn blocking_requests_include_yes_when_consent_granted() {
    let _lock = consent_test_lock()
      .lock()
      .expect("consent test lock should not be poisoned");
    let config = IndigaugeConfig::new("test-game", "public-key", "1.0.0");
    let client = BlockingClient::new();
    let http = SdkBlockingHttpClient::new(&client, &config);
    set_telemetry_consent(true);

    let heartbeat = http.heartbeat("session-token").expect("heartbeat request should build");
    assert_eq!(heartbeat.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_ACCEPTED);

    let screenshot = http
      .feedback_screenshot("session-token", "feedback-id", vec![0x89, 0x50, 0x4E, 0x47])
      .expect("screenshot request should build");
    assert_eq!(screenshot.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_ACCEPTED);
  }

  #[cfg(not(target_family = "wasm"))]
  #[test]
  fn blocking_requests_include_no_when_consent_not_granted() {
    let _lock = consent_test_lock()
      .lock()
      .expect("consent test lock should not be poisoned");
    let config = IndigaugeConfig::new("test-game", "public-key", "1.0.0");
    let client = BlockingClient::new();
    let http = SdkBlockingHttpClient::new(&client, &config);
    set_telemetry_consent(false);

    let heartbeat = http.heartbeat("session-token").expect("heartbeat request should build");
    assert_eq!(heartbeat.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_DECLINED);

    let screenshot = http
      .feedback_screenshot("session-token", "feedback-id", vec![0x89, 0x50, 0x4E, 0x47])
      .expect("screenshot request should build");
    assert_eq!(screenshot.headers()[USER_CONSENT_HEADER_NAME], USER_CONSENT_HEADER_VALUE_DECLINED);
  }
}
