//! Small thread tools: a re-entrant lock (Python `threading.RLock`) and a one-shot flag
//! (Python `threading.Event`).

use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

/// Lock a mutex, ignoring poison: a panicked test thread must not wedge every other one.
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
pub(crate) struct RLock {
    st: Mutex<(Option<ThreadId>, usize)>,
    cv: Condvar,
}

impl RLock {
    /// Take the lock; returns the depth after taking it (1 for the outer call).
    pub(crate) fn acquire(&self) -> usize {
        let me = thread::current().id();
        let mut g = lock(&self.st);
        loop {
            match g.0 {
                None => {
                    *g = (Some(me), 1);
                    return 1;
                }
                Some(owner) if owner == me => {
                    g.1 += 1;
                    return g.1;
                }
                _ => g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner()),
            }
        }
    }

    /// How deep the calling thread holds the lock (0 when it does not hold it).
    pub(crate) fn depth(&self) -> usize {
        let g = lock(&self.st);
        if g.0 == Some(thread::current().id()) {
            g.1
        } else {
            0
        }
    }

    pub(crate) fn release(&self) {
        let mut g = lock(&self.st);
        g.1 = g.1.saturating_sub(1);
        if g.1 == 0 {
            g.0 = None;
            self.cv.notify_one();
        }
    }

    pub(crate) fn guard(&self) -> RGuard<'_> {
        self.acquire();
        RGuard(self)
    }
}

pub(crate) struct RGuard<'a>(&'a RLock);

impl Drop for RGuard<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Set once, waited on by many.
#[derive(Default)]
pub struct Flag {
    set: Mutex<bool>,
    cv: Condvar,
}

impl Flag {
    pub fn set(&self) {
        *lock(&self.set) = true;
        self.cv.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *lock(&self.set)
    }

    /// Wait until set or `timeout` seconds pass (a non-finite timeout waits forever). True when set.
    pub fn wait(&self, timeout: f64) -> bool {
        let deadline = if timeout.is_finite() {
            Some(Instant::now() + Duration::from_secs_f64(timeout.max(0.0)))
        } else {
            None
        };
        let mut g = lock(&self.set);
        while !*g {
            match deadline {
                None => g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner()),
                Some(d) => {
                    let left = d.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    g = self
                        .cv
                        .wait_timeout(g, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0;
                }
            }
        }
        true
    }
}
