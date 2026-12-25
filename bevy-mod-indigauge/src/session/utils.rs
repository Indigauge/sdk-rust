#[cfg(feature = "panic_handler")]
use indigauge_core::{
  panic::panic_handler_with_config,
  state::{consent_generation, session_generation},
  types::IndigaugeConfig,
};
#[cfg(feature = "panic_handler")]
use std::{
  panic::PanicHookInfo,
  sync::{Arc, Mutex, Once},
  time::Instant,
};

#[cfg(feature = "panic_handler")]
type Hook = Arc<dyn Fn(&PanicHookInfo<'_>) + Send + Sync + 'static>;

/// Keep one process hook instead of chaining a new closure (and retaining the
/// previous session's token) each time a player starts another session.
#[cfg(feature = "panic_handler")]
static ACTIVE_HOOK: Mutex<Option<((u64, u64), Hook)>> = Mutex::new(None);
#[cfg(feature = "panic_handler")]
static INSTALL: Once = Once::new();

#[cfg(feature = "panic_handler")]
pub(crate) fn install_panic_handler(config: IndigaugeConfig, token: String, start: Instant) {
  INSTALL.call_once(|| {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      // Never block the panic path on a poisoned/contended SDK lock.
      let active = ACTIVE_HOOK.try_lock().ok().and_then(|hook| {
        let (generation, callback) = hook.as_ref()?;
        (*generation == (session_generation(), consent_generation())).then(|| callback.clone())
      });
      if let Some(callback) = active {
        callback(info);
      }
      previous(info);
    }));
  });
  let generation = (session_generation(), consent_generation());
  let hook = Arc::new(panic_handler_with_config(config, token, start));
  *ACTIVE_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = Some((generation, hook));
}

#[cfg(feature = "panic_handler")]
pub(crate) fn clear_panic_handler() {
  *ACTIVE_HOOK.lock().unwrap_or_else(|error| error.into_inner()) = None;
}
