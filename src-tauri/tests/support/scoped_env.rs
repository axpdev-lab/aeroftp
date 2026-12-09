//! A process-wide environment variable changed for the length of a scope.
//!
//! The integration tests that redirect one (`HOME`, so an accepted host key
//! cannot reach the real `known_hosts`; the SFTP read pipeline flag) include
//! this file. A variable set and never put back stays set for every test
//! after it in the same binary, `HOME` pointing at a directory that test has
//! deleted; a restore written at the end of a test is skipped by an assertion
//! that fails before it.

use std::ffi::{OsStr, OsString};

/// `name` changed until the guard drops, then put back as it was (or removed
/// if it was not set), unwinding included. The environment is process-wide:
/// the tests that change the same variable hold one lock while a guard lives.
///
/// That lock does not make `set_var` and `remove_var` sound on its own: on
/// Unix they need that no other thread reads or writes the environment during
/// the call, and a parallel test in the same binary may still read it, or change it without the lock. That
/// is an accepted test-only risk; this file is compiled into tests only.
pub struct ScopedEnv {
    name: &'static str,
    previous: Option<OsString>,
}

impl ScopedEnv {
    /// Set `name` to `value`.
    pub fn set(name: &'static str, value: impl AsRef<OsStr>) -> Self {
        let previous = std::env::var_os(name);
        // SAFETY: needs no other thread reading or writing the environment during the call. The caller's lock serializes the tests that change `name`; another parallel test reading the environment, or changing it without the lock, is not excluded (accepted test-only risk, see the type docs).
        unsafe { std::env::set_var(name, value) };
        Self { name, previous }
    }

    /// Remove `name`.
    #[allow(dead_code)] // Not every test that includes this file removes one.
    pub fn remove(name: &'static str) -> Self {
        let previous = std::env::var_os(name);
        // SAFETY: as in `set`: the caller's lock serializes the tests that change `name`; another parallel test touching the environment is the accepted test-only risk.
        unsafe { std::env::remove_var(name) };
        Self { name, previous }
    }
}

impl Drop for ScopedEnv {
    fn drop(&mut self) {
        match self.previous.take() {
            // SAFETY: as in `set`: the caller's lock, held while the guard lives, serializes the tests that change `name`; another parallel test touching the environment is the accepted test-only risk.
            Some(value) => unsafe { std::env::set_var(self.name, value) },
            // SAFETY: as in `set`: the caller's lock, held while the guard lives, serializes the tests that change `name`; another parallel test touching the environment is the accepted test-only risk.
            None => unsafe { std::env::remove_var(self.name) },
        }
    }
}
