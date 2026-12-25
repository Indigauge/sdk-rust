#![cfg(not(target_family = "wasm"))]
use indigauge_core::{
  remote_config::{ExposureOutcome, RemoteConfigClient, RemoteConfigError},
  state::set_telemetry_consent,
  types::{ExperimentVariant, IndigaugeConfig},
};
use serde_json::{Value, json};
use std::{
  io::{BufRead, BufReader, Read, Write},
  net::{TcpListener, TcpStream},
  sync::{Arc, Mutex, mpsc},
  thread,
  time::Duration,
};

const ID: &str = "01900000-0000-7000-8000-000000000001";

fn read_request(stream: &mut TcpStream) -> (String, String, String) {
  stream.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
  let mut reader = BufReader::new(stream);
  let mut request = String::new();
  reader.read_line(&mut request).unwrap();
  let mut headers = String::new();
  let mut size = 0;
  loop {
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    if line == "\r\n" || line.is_empty() {
      break;
    }
    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
      size = value.trim().parse().unwrap();
    }
    headers.push_str(&line);
  }
  let mut body = vec![0; size];
  reader.read_exact(&mut body).unwrap();
  (request, headers.to_ascii_lowercase(), String::from_utf8(body).unwrap())
}
fn reply(mut stream: TcpStream, status: u16, body: Value) {
  let body = body.to_string();
  let _ = write!(
    stream,
    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
    body.len()
  );
}
fn resolution(revision: u64, values: Value, variant: &str) -> Value {
  json!({"revision":revision,"values":values,"assignments":[{"experimentId":ID,"variant":variant}]})
}

#[test]
fn remote_config_public_api_real_http_session_and_exposure() {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let base = format!("http://{}", listener.local_addr().unwrap());
  let requests = Arc::new(Mutex::new(Vec::new()));
  let observed = requests.clone();
  let (arrived_tx, arrived_rx) = mpsc::channel();
  let (release_tx, release_rx) = mpsc::channel();
  let server = thread::spawn(move || {
    let responses = [
      (200, resolution(7, json!({"flag":true,"num":3.5,"theme":"compact","obj":{"x":1},"wrong":"bad"}), "treatment")),
      (409, json!({})),
      (200, resolution(8, json!({"flag":false}), "control")),
      (200, json!({"recorded":true})),
      (200, json!({"recorded":false})),
      (503, json!({})),
      (200, resolution(9, json!({"flag":true}), "treatment")),
      (401, json!({})),
      (429, json!({})),
      (200, json!({"unexpected":true})),
      (200, resolution(10, json!({"huge":"x".repeat(512*1024)}), "control")),
    ];
    for (index, (status, body)) in responses.into_iter().enumerate() {
      let (mut stream, _) = listener.accept().unwrap();
      let request = read_request(&mut stream);
      assert!(request.1.contains("x-indigauge-user-consent: true"));
      assert!(request.1.contains("x-indigauge-key: session-"));
      assert!(!request.1.contains("game-key"));
      observed.lock().unwrap().push(request);
      if index == 6 {
        arrived_tx.send(()).unwrap();
        release_rx.recv_timeout(Duration::from_secs(4)).unwrap();
      }
      reply(stream, status, body);
    }
  });
  let client = RemoteConfigClient::new(IndigaugeConfig::new("mock", "game-key", "1").with_api_base(base));
  futures_lite::future::block_on(async_compat::Compat::new(async {
    set_telemetry_consent(false);
    client.sync_session(Some("session-a"));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Unavailable));
    assert!(!client.snapshot().boolean("flag", false));
    set_telemetry_consent(true);
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Unavailable));
    client.sync_session(Some("session-a"));
    let abandoned = client.refresh();
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Busy));
    client.sync_session(None);
    client.sync_session(Some("session-a"));
    assert_eq!(abandoned.await.err(), Some(RemoteConfigError::Unavailable));
    assert!(requests.lock().unwrap().is_empty());
    let snap = client.refresh().await.unwrap();
    assert_eq!(snap.revision(), Some(7));
    assert!(snap.boolean("flag", false));
    assert_eq!(snap.number("num", 0.0), 3.5);
    assert_eq!(snap.string("theme", "fallback"), "compact");
    assert_eq!(snap.json("obj", json!({})), json!({"x":1}));
    assert_eq!(snap.number("wrong", 2.0), 2.0);
    assert_eq!(snap.assignments()[0].variant, ExperimentVariant::Treatment);
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Backoff));
    let ticket = snap.exposure_ticket(ID).unwrap();
    assert_eq!(ticket.revision(), 7);
    assert_eq!(client.record_exposure(ticket.clone()).await.err(), Some(RemoteConfigError::Stale));
    assert_eq!(requests.lock().unwrap().len(), 3);
    assert_eq!(snap.revision(), None);
    assert_eq!(client.record_exposure(ticket).await.err(), Some(RemoteConfigError::Stale));
    let next = client.snapshot();
    assert_eq!(next.revision(), Some(8));
    assert!(!next.boolean("flag", true));
    assert_eq!(next.string("theme", "fallback"), "fallback");
    let new_ticket = next.exposure_ticket(ID).unwrap();
    assert_eq!(new_ticket.variant(), ExperimentVariant::Control);
    assert_eq!(client.record_exposure(new_ticket.clone()).await, Ok(ExposureOutcome::Recorded));
    assert_eq!(client.record_exposure(new_ticket).await, Ok(ExposureOutcome::AlreadyRecorded));
    assert_eq!(requests.lock().unwrap().len(), 5);
    let previous_ticket = next.exposure_ticket(ID).unwrap();
    client.sync_session(Some("session-b"));
    assert_eq!(next.revision(), None);
    assert_eq!(client.record_exposure(previous_ticket).await.err(), Some(RemoteConfigError::Stale));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Http(503)));
    assert!(client.snapshot().boolean("flag", true));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Backoff));
    client.sync_session(Some("session-c"));
    let handle = client.clone();
    let revoker = thread::spawn(move || {
      arrived_rx.recv_timeout(Duration::from_secs(4)).unwrap();
      set_telemetry_consent(false);
      set_telemetry_consent(true);
      handle.sync_session(Some("session-d"));
      release_tx.send(()).unwrap();
    });
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Unavailable));
    revoker.join().unwrap();
    assert_eq!(client.snapshot().revision(), None);
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Http(401)));
    client.sync_session(Some("session-d"));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Unavailable));
    client.sync_session(Some("session-e"));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Http(429)));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::Backoff));
    client.sync_session(Some("session-f"));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::InvalidResponse));
    assert_eq!(client.snapshot().revision(), None);
    client.sync_session(Some("session-g"));
    assert_eq!(client.refresh().await.err(), Some(RemoteConfigError::InvalidResponse));
    assert_eq!(client.snapshot().revision(), None);
    client.sync_session(None);
    set_telemetry_consent(false);
  }));
  server.join().unwrap();
  let requests = requests.lock().unwrap();
  assert!(requests[0].0.starts_with("POST /v1/remote-config/resolve "));
  assert!(requests[0].2.is_empty());
  assert!(requests[1].0.starts_with("POST /v1/remote-config/exposure "));
  assert_eq!(
    serde_json::from_str::<Value>(&requests[1].2).unwrap(),
    json!({"experimentId":ID,"variant":"treatment","revision":7})
  );
  assert_eq!(
    serde_json::from_str::<Value>(&requests[3].2).unwrap(),
    json!({"experimentId":ID,"variant":"control","revision":8})
  );
}
