use std::{
  future::Future,
  ops::{Deref, DerefMut},
};

use bevy::{
  ecs::system::{EntityCommands, IntoObserverSystem, SystemParam},
  prelude::*,
  tasks::IoTaskPool,
};

use bevy::log::{debug, error, info};
use indigauge_core::http::{SdkResponse, decode_json_body, decode_utf8_body, send_request};
pub use reqwest;
pub use reqwest::StatusCode;
pub use reqwest::header::HeaderMap;

#[cfg(target_family = "wasm")]
use crossbeam_channel::{Receiver, bounded};

#[cfg(not(target_family = "wasm"))]
use {bevy::tasks::Task, futures_lite::future};

#[derive(Debug, Hash, PartialEq, Eq, Clone, SystemSet)]
pub struct HttpRequestSet;

#[derive(Default)]
pub struct ReqwestPlugin;

impl Plugin for ReqwestPlugin {
  fn build(&self, app: &mut App) {
    app.init_resource::<ReqwestClient>();

    app.add_systems(
      PreUpdate,
      (Self::cleanup_finished_request_entities, Self::poll_inflight_requests)
        .chain()
        .in_set(HttpRequestSet),
    );
  }
}

impl ReqwestPlugin {
  fn cleanup_finished_request_entities(
    mut commands: Commands,
    q: Query<Entity, (With<DespawnReqwestEntity>, Without<ReqwestInflight>)>,
  ) {
    for entity in q.iter() {
      if let Ok(mut ec) = commands.get_entity(entity) {
        ec.despawn();
      }
    }
  }

  fn poll_inflight_requests(mut commands: Commands, mut requests: Query<(Entity, &mut ReqwestInflight)>) {
    for (entity, mut inflight) in requests.iter_mut() {
      debug!("polling request: {entity:?}");

      let Some(result) = inflight.poll() else {
        continue;
      };

      match result {
        Ok(response) => {
          commands.trigger(ReqwestResponseEvent::new(entity, response.body, response.status, response.headers));
        },
        Err(error) => {
          commands.trigger(ReqwestErrorEvent { entity, error });
        },
      }

      if let Ok(mut ec) = commands.get_entity(entity) {
        ec.remove::<ReqwestInflight>();
      }
    }
  }
}

pub struct IndigaugeHttpRequestBuilder<'a>(EntityCommands<'a>);

impl<'a> IndigaugeHttpRequestBuilder<'a> {
  pub(crate) fn id(&self) -> Entity {
    self.0.id()
  }

  pub fn on_response<RM, OR: IntoObserverSystem<ReqwestResponseEvent, RM>>(mut self, on_response: OR) -> Self {
    self.0.observe(on_response);
    self
  }

  pub fn on_json_response<
    T: std::marker::Sync + std::marker::Send + serde::de::DeserializeOwned + 'static,
    RM,
    OR: IntoObserverSystem<JsonResponse<T>, RM>,
  >(
    mut self,
    on_response: OR,
  ) -> Self {
    self.0.observe(|evt: On<ReqwestResponseEvent>, mut commands: Commands| {
      let entity = evt.event().entity;

      match evt.event().deserialize_json::<T>() {
        Ok(data) => {
          commands.trigger(JsonResponse { entity, data });
        },
        Err(error) => {
          error!("deserialization error: {error}");
          debug!("response body: {}", evt.event().as_str().unwrap_or("failed to read response body"));
        },
      }
    });

    self.0.observe(on_response);
    self
  }

  pub fn on_error<EM, OE: IntoObserverSystem<ReqwestErrorEvent, EM>>(mut self, on_error: OE) -> Self {
    self.0.observe(on_error);
    self
  }
}

#[derive(SystemParam)]
pub struct IndigaugeHttp<'w, 's> {
  commands: Commands<'w, 's>,
  client: Res<'w, ReqwestClient>,
}

impl<'w, 's> IndigaugeHttp<'w, 's> {
  pub fn send(&mut self, request: reqwest::Request) -> IndigaugeHttpRequestBuilder<'_> {
    let inflight = self.create_inflight_task(request);
    IndigaugeHttpRequestBuilder(self.commands.spawn((inflight, DespawnReqwestEntity)))
  }

  pub fn send_using_entity(
    &mut self,
    entity: Entity,
    request: reqwest::Request,
  ) -> Result<IndigaugeHttpRequestBuilder<'_>, Box<dyn std::error::Error>> {
    let inflight = self.create_inflight_task(request);
    let mut ec = self.commands.get_entity(entity)?;
    info!("inserting request on entity: {entity:?}");
    ec.insert(inflight);
    Ok(IndigaugeHttpRequestBuilder(ec))
  }

  pub fn client(&self) -> &reqwest::Client {
    &self.client.0
  }

  fn create_inflight_task(&self, request: reqwest::Request) -> ReqwestInflight {
    let client = self.client.0.clone();
    ReqwestInflight(AsyncRequest::spawn(async move { perform_request(client, request).await }))
  }
}

impl<'w, 's> Deref for IndigaugeHttp<'w, 's> {
  type Target = reqwest::Client;

  fn deref(&self) -> &Self::Target {
    self.client()
  }
}

#[derive(Component)]
pub struct DespawnReqwestEntity;

#[derive(Resource)]
pub struct ReqwestClient(pub reqwest::Client);

impl Default for ReqwestClient {
  fn default() -> Self {
    Self(reqwest::Client::new())
  }
}

impl Deref for ReqwestClient {
  type Target = reqwest::Client;

  fn deref(&self) -> &Self::Target {
    &self.0
  }
}

impl DerefMut for ReqwestClient {
  fn deref_mut(&mut self) -> &mut Self::Target {
    &mut self.0
  }
}

/// Shared, bounded asynchronous operation slot for HTTP and typed core SDK tasks.
/// Dropping a native pending slot cancels the task; WASM receivers discard late
/// results. The SDK core also invalidates requests by their captured scope.
pub(crate) enum AsyncRequest<T> {
  Idle,
  #[cfg(not(target_family = "wasm"))]
  Pending(Task<T>),
  #[cfg(target_family = "wasm")]
  Pending(Receiver<T>),
  Complete(T),
}

impl<T: Send + 'static> AsyncRequest<T> {
  #[cfg(not(target_family = "wasm"))]
  pub(crate) fn spawn(request: impl Future<Output = T> + Send + 'static) -> Self {
    Self::Pending(IoTaskPool::get().spawn(async_compat::Compat::new(request)))
  }

  #[cfg(target_family = "wasm")]
  pub(crate) fn spawn(request: impl Future<Output = T> + 'static) -> Self {
    let (tx, rx) = bounded(1);
    IoTaskPool::get()
      .spawn(async move {
        let _ = tx.send(request.await);
      })
      .detach();
    Self::Pending(rx)
  }

  fn poll(&mut self) {
    let Self::Pending(task) = self else {
      return;
    };
    #[cfg(not(target_family = "wasm"))]
    let result = future::block_on(future::poll_once(task));
    #[cfg(target_family = "wasm")]
    let result = task.try_recv().ok();
    if let Some(result) = result {
      *self = Self::Complete(result);
    }
  }

  /// Poll once without blocking, retaining a completed result until consumed.
  pub(crate) fn is_pending(&mut self) -> bool {
    self.poll();
    matches!(self, Self::Pending(_))
  }

  pub(crate) fn take_result(&mut self) -> Option<T> {
    self.poll();
    if matches!(self, Self::Complete(_))
      && let Self::Complete(result) = std::mem::replace(self, Self::Idle)
    {
      Some(result)
    } else {
      None
    }
  }
}

type InflightResult = Result<SdkResponse, reqwest::Error>;

#[derive(Component)]
#[component(storage = "SparseSet")]
pub struct ReqwestInflight(AsyncRequest<InflightResult>);

impl ReqwestInflight {
  fn poll(&mut self) -> Option<InflightResult> {
    self.0.take_result()
  }
}

#[derive(Clone, EntityEvent, Debug)]
pub struct ReqwestResponseEvent {
  pub(crate) entity: Entity,
  bytes: bytes::Bytes,
  status: StatusCode,
  headers: HeaderMap,
}

#[derive(EntityEvent, Debug)]
pub struct ReqwestErrorEvent {
  pub entity: Entity,
  pub error: reqwest::Error,
}

impl ReqwestResponseEvent {
  #[inline]
  pub fn body(&self) -> &bytes::Bytes {
    &self.bytes
  }

  pub fn as_str(&self) -> anyhow::Result<&str> {
    Ok(decode_utf8_body(&self.bytes)?)
  }

  pub fn as_string(&self) -> anyhow::Result<String> {
    Ok(self.as_str()?.to_string())
  }

  pub fn deserialize_json<T: serde::de::DeserializeOwned>(&self) -> anyhow::Result<T> {
    Ok(decode_json_body(&self.bytes)?)
  }

  #[inline]
  pub fn status(&self) -> StatusCode {
    self.status
  }

  #[inline]
  pub fn response_headers(&self) -> &HeaderMap {
    &self.headers
  }

  pub(crate) fn new(entity: Entity, bytes: bytes::Bytes, status: StatusCode, headers: HeaderMap) -> Self {
    Self {
      entity,
      bytes,
      status,
      headers,
    }
  }
}

#[derive(EntityEvent)]
pub struct JsonResponse<T> {
  pub entity: Entity,
  pub data: T,
}

async fn perform_request(client: reqwest::Client, request: reqwest::Request) -> InflightResult {
  send_request(&client, request).await
}
