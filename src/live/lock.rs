//! Taking a lock whose last holder may have panicked. What these locks hold is whole at every
//! step, so what it left is still good.

use std::sync::{Mutex, MutexGuard};

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}
