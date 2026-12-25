use bevy::prelude::*;
use serde::Serialize;
use std::marker::PhantomData;

/// Resource holding the active session API key/token.
#[derive(Resource, Deref)]
pub struct SessionApiKey(pub String);

impl SessionApiKey {
  pub(crate) fn new(key: impl Into<String>) -> Self {
    Self(key.into())
  }
}

/// Tracks a pending live start request against current session and consent epochs.
#[derive(Resource, Default)]
pub struct SessionStartAttempt(Option<(Entity, (u64, u64))>);

impl SessionStartAttempt {
  pub(crate) fn pending(&self) -> bool {
    self.0.is_some()
  }

  pub(crate) fn is_current(&self, epochs: (u64, u64)) -> bool {
    self.0.is_some_and(|(_, current)| current == epochs)
  }

  pub(crate) fn set(&mut self, entity: Entity, epochs: (u64, u64)) {
    self.0 = Some((entity, epochs));
  }

  pub(crate) fn cancel(&mut self, commands: &mut Commands) {
    if let Some((entity, _)) = self.0.take()
      && let Ok(mut entity) = commands.get_entity(entity)
    {
      entity.despawn();
    }
  }

  pub(crate) fn take_for(&mut self, entity: Entity) -> Option<(u64, u64)> {
    if self.0.is_some_and(|(pending, _)| pending == entity) {
      self.0.take().map(|(_, epochs)| epochs)
    } else {
      None
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn stale_start_callback_cannot_consume_new_attempt() {
    let mut world = World::new();
    let old = world.spawn_empty().id();
    let new = world.spawn_empty().id();
    let mut attempt = SessionStartAttempt::default();
    attempt.set(old, (1, 1));
    attempt.set(new, (2, 3));
    assert_eq!(attempt.take_for(old), None);
    assert!(attempt.is_current((2, 3)));
    assert_eq!(attempt.take_for(new), Some((2, 3)));
    assert!(!attempt.pending());
  }
}

/// Marker metadata type for integrations that do not use session metadata.
#[derive(Resource, Serialize)]
pub struct EmptySessionMeta;

/// Internal resource that tracks whether session metadata needs syncing.
#[derive(Resource)]
pub struct SessionMeta<T: Resource + Serialize> {
  pub(crate) is_changed: bool,
  data: PhantomData<T>,
}

impl<T> Default for SessionMeta<T>
where
  T: Resource + Serialize,
{
  fn default() -> Self {
    Self {
      is_changed: false,
      data: PhantomData,
    }
  }
}
