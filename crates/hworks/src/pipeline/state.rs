use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

pub struct RequestState<T>(Arc<Mutex<T>>);

impl<T> RequestState<T> {
    pub fn lock(&self) -> MutexGuard<'_, T> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<T: Default> Default for RequestState<T> {
    fn default() -> Self {
        Self(Arc::default())
    }
}

impl<T> Clone for RequestState<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> fmt::Debug for RequestState<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestState(..)")
    }
}
