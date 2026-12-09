//! Test-only helpers for the environment.
//!
//! Here rather than in one module's `mod tests` because more than one module
//! needs it: anything that reads a variable has to be tested against a value it
//! controls, and the process environment is shared by every test in the binary.

use std::sync::{Mutex, MutexGuard};

/// Serialises every test that manipulates the environment.
///
/// The process environment is global to the test binary — unlike the temp
/// directories the tests otherwise build their fixtures in — so two tests that
/// set the same variable are not independent. Without this, `kilo_creds_*` is
/// the reproducible casualty: it clears `XDG_CONFIG_HOME` while a neighbouring
/// test has it set to its own fixture, and the one that restores *last* writes
/// the other's value into the shared slot. Whether the variable ends up absent
/// or pointing at the other test's directory then depends on thread timing,
/// which is why it passed locally and failed on CI.
///
/// A test takes the lock for as long as its guards live, not per guard: a test
/// that sets four variables holds four `EnvGuard`s, and each one taking the same
/// non-reentrant lock would deadlock on the second. [`EnvGuard`] acquires it on
/// a test's first guard and the *last* guard's drop releases it — which is the
/// same span the guards already cover.
static ENV_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    /// This thread's hold on [`ENV_LOCK`], and how many concurrent guards are
    /// relying on it. Each thread runs one test at a time, so a thread-local
    /// depth is a test's depth.
    static HELD: std::cell::RefCell<Option<(MutexGuard<'static, ()>, usize)>> =
        const { std::cell::RefCell::new(None) };
}

/// Take the environment lock, or deepen this thread's existing hold on it.
fn acquire() -> bool {
    HELD.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_mut() {
            // Already held by this thread: one more guard, no second lock.
            Some((_, depth)) => {
                *depth += 1;
                false
            }
            None => {
                // `unwrap_or_else(PoisonError::into_inner)`: a test that panicked
                // while holding the lock left the variable it was setting in
                // whatever state it reached, but the lock itself is still sound —
                // the value it protects is the environment, which any subsequent
                // test sets explicitly anyway. Refusing to run the rest of the
                // suite over that would turn one flaky test into a red binary.
                let guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
                *slot = Some((guard, 1));
                true
            }
        }
    })
}

/// One variable set for the duration of a test, put back afterwards.
///
/// The guard must be *bound* (`let _g = EnvGuard::set(…)`) — a bare
/// `EnvGuard::set(…)` as a statement restores the value on the spot.
///
/// Also the test's handle on [`ENV_LOCK`]: taking one serialises the test
/// against every other test that takes one. Guards may be dropped in any order;
/// the lock is released by whichever is last on its thread.
pub(crate) struct EnvGuard {
    name: &'static str,
    previous: Option<std::ffi::OsString>,
    /// Whether this guard is the one holding the thread's depth — `false` means
    /// it shares a lock that an earlier guard on the same thread is counting.
    _inner: bool,
}

impl EnvGuard {
    pub(crate) fn set(name: &'static str, value: Option<&str>) -> Self {
        // The lock first: it is the set-then-set race, not the read, that this
        // exists to remove, and it has to be held before the value is changed.
        let took = acquire();
        let previous = std::env::var_os(name);
        match value {
            Some(v) => std::env::set_var(name, v),
            None => std::env::remove_var(name),
        }
        EnvGuard {
            name,
            previous,
            _inner: took,
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(v) => std::env::set_var(self.name, v),
            None => std::env::remove_var(self.name),
        }
        HELD.with(|slot| {
            let mut slot = slot.borrow_mut();
            // Last guard on this thread: releasing the guard drops the lock.
            if let Some((_, depth)) = slot.as_mut() {
                *depth -= 1;
                if *depth == 0 {
                    *slot = None;
                }
            }
        });
    }
}
