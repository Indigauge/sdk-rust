use indigauge_core::state::{
  clear_session_start_instant, get_active_session_start_instant, session_generation, set_session_start_instant,
};
use std::time::{Duration, Instant};

#[test]
#[allow(deprecated)]
fn legacy_timestamp_remains_first_session_while_active_timestamp_rolls_over() {
  use indigauge_core::state::get_session_start_instant;

  let first: Instant = Instant::now();
  let second = first + Duration::from_secs(1);
  assert_eq!(get_session_start_instant(), None);
  assert_eq!(get_active_session_start_instant(), None);
  set_session_start_instant(first).unwrap();
  let legacy: &'static Instant = get_session_start_instant().unwrap();
  assert_eq!(*legacy, first);
  assert_eq!(get_active_session_start_instant(), Some(first));
  assert!(set_session_start_instant(second).is_err());
  let generation = session_generation();
  clear_session_start_instant();
  assert!(session_generation() > generation);
  assert_eq!(get_active_session_start_instant(), None);
  assert!(std::ptr::eq(get_session_start_instant().unwrap(), legacy));
  set_session_start_instant(second).unwrap();
  assert_eq!(get_active_session_start_instant(), Some(second));
  assert!(std::ptr::eq(get_session_start_instant().unwrap(), legacy));
  assert_eq!(*legacy, first);
  clear_session_start_instant();
}
