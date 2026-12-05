//! Credential resolution: `GITHUB_TOKEN` → `GH_TOKEN` → lazy `gh auth token`.
//!
//! ## Single-flight protocol
//! `gh` lookups and forced refreshes run under one `in_flight` flag guarded by
//! `Mutex<CredState>` + `Condvar`. No lock is held while `gh` runs. Every
//! published gh outcome (success or miss) bumps `generation`; a refresh for a
//! stale credential reuses any newer published generation instead of
//! re-executing `gh`, so a late 401 for token A never invalidates token B.
//! Miss TTLs are stamped with the completion time, and `now` is re-read after
//! every condvar wake.

use std::collections::VecDeque;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use crate::sys::{Clock, CommandRunner, EnvSource};

/// How long a failed `gh auth token` lookup suppresses further attempts.
pub const GH_MISS_TTL: Duration = Duration::from_secs(60);
/// How many past gh-sourced tokens are remembered for output sanitization.
const KNOWN_GH_TOKENS: usize = 4;

pub const GITHUB_TOKEN_ENV: &str = "GITHUB_TOKEN";
pub const GH_TOKEN_ENV: &str = "GH_TOKEN";

/// A GitHub token. `Debug` is redacted, there is no `Display`, and the only
/// accessor is [`Token::expose_secret`].
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(<redacted>)")
    }
}

/// Where a credential came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    GithubTokenEnv,
    GhTokenEnv,
    GhCli,
}

/// A resolved credential. Env credentials always have generation 0.
#[derive(Clone)]
pub struct Credential {
    token: Token,
    source: TokenSource,
    generation: u64,
}

impl Credential {
    pub fn token(&self) -> &Token {
        &self.token
    }

    pub fn source(&self) -> TokenSource {
        self.source
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("source", &self.source)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// Why `gh auth token` did not produce a credential. No subprocess output or
/// `io::Error` message is ever retained.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GhStatus {
    NotInstalled,
    NotAuthenticated { code: Option<i32> },
    EmptyOutput,
    SpawnFailed { kind: io::ErrorKind },
    SuppressedByMissTtl { retry_in_secs: u64 },
    RunnerPanicked,
}

impl fmt::Display for GhStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInstalled => f.write_str("gh: not installed"),
            Self::NotAuthenticated { code: Some(code) } => {
                write!(f, "gh: not authenticated, exit {code}")
            }
            Self::NotAuthenticated { code: None } => {
                f.write_str("gh: not authenticated, terminated by signal")
            }
            Self::EmptyOutput => f.write_str("gh: `gh auth token` printed no token"),
            Self::SpawnFailed { kind } => write!(f, "gh: could not run `gh` ({kind})"),
            Self::SuppressedByMissTtl { retry_in_secs } => write!(
                f,
                "gh: a recent lookup failed; not retrying for {retry_in_secs}s"
            ),
            Self::RunnerPanicked => f.write_str("gh credential lookup failed unexpectedly"),
        }
    }
}

/// Credential failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthError {
    NoCredentials { gh: GhStatus },
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCredentials { gh } => write!(
                f,
                "no GitHub credentials: set GITHUB_TOKEN or GH_TOKEN, or run `gh auth login` ({gh})"
            ),
        }
    }
}

impl std::error::Error for AuthError {}

#[derive(Clone, Copy)]
struct GhMiss {
    at: SystemTime,
    status: GhStatus,
}

#[derive(Default)]
struct CredState {
    /// Bumped on every published gh outcome (success or miss).
    generation: u64,
    /// gh-sourced only.
    cached: Option<Credential>,
    miss: Option<GhMiss>,
    /// A gh exec (lookup or refresh) is running.
    in_flight: bool,
    /// Most recent gh-sourced tokens, newest last.
    known: VecDeque<Token>,
}

/// Resolves and caches GitHub credentials. `Send + Sync`; safe to share
/// between a request thread and a polling thread.
pub struct CredentialProvider {
    env: Arc<dyn EnvSource>,
    runner: Arc<dyn CommandRunner>,
    clock: Arc<dyn Clock>,
    state: Mutex<CredState>,
    cv: Condvar,
    waiters: AtomicUsize,
}

impl fmt::Debug for CredentialProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.lock();
        f.debug_struct("CredentialProvider")
            .field("generation", &st.generation)
            .field("cached_source", &st.cached.as_ref().map(|c| c.source))
            .finish_non_exhaustive()
    }
}

/// Which acquisition is being performed.
#[derive(Clone, Copy)]
enum Acquire {
    Current,
    /// Refresh after a 401 for a gh credential of this generation.
    Refresh {
        stale_generation: u64,
    },
}

/// Cleans up a claimed `in_flight` slot if the claiming thread unwinds.
///
/// Invariant: at every use site the guard binding is declared **before** any
/// `MutexGuard<CredState>` binding in the same scope, and the lock is only
/// taken in nested blocks, so on unwind the mutex guard is always dropped (and
/// the mutex poisoned) before this `Drop` re-locks it.
struct InFlightGuard<'a> {
    provider: &'a CredentialProvider,
    /// `Some` while armed: the timestamp read under the lock at claim time.
    fallback_at: Option<SystemTime>,
}

impl<'a> InFlightGuard<'a> {
    fn unarmed(provider: &'a CredentialProvider) -> Self {
        Self {
            provider,
            fallback_at: None,
        }
    }

    fn arm(&mut self, now: SystemTime) {
        self.fallback_at = Some(now);
    }

    fn disarm(&mut self) {
        self.fallback_at = None;
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        // Calls no Clock, CommandRunner or other injectable code.
        if let Some(at) = self.fallback_at.take() {
            let mut st = self.provider.lock();
            st.generation += 1;
            st.cached = None;
            st.miss = Some(GhMiss {
                at,
                status: GhStatus::RunnerPanicked,
            });
            st.in_flight = false;
            self.provider.cv.notify_all();
        }
    }
}

impl CredentialProvider {
    /// Constructs a provider. Nothing is read or executed until first use.
    pub fn new(
        env: Arc<dyn EnvSource>,
        runner: Arc<dyn CommandRunner>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            env,
            runner,
            clock,
            state: Mutex::new(CredState::default()),
            cv: Condvar::new(),
            waiters: AtomicUsize::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CredState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn env_token(&self, key: &str) -> Option<String> {
        self.env
            .var(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    }

    fn env_credential(&self) -> Option<Credential> {
        [
            (GITHUB_TOKEN_ENV, TokenSource::GithubTokenEnv),
            (GH_TOKEN_ENV, TokenSource::GhTokenEnv),
        ]
        .into_iter()
        .find_map(|(key, source)| {
            self.env_token(key).map(|value| Credential {
                token: Token(value),
                source,
                generation: 0,
            })
        })
    }

    /// Returns the current credential. Env vars are re-read on every call;
    /// `gh auth token` runs only when both are unset, at most once at a time.
    pub fn current(&self) -> Result<Credential, AuthError> {
        if let Some(cred) = self.env_credential() {
            return Ok(cred);
        }
        self.acquire(Acquire::Current)
    }

    /// Called after a 401 for `stale`. Env credentials are never refreshed
    /// (`Ok(None)`). For gh credentials this reuses a newer published
    /// generation when one exists, and otherwise force-re-executes gh once
    /// (respecting the miss TTL).
    pub fn refresh_after_unauthorized(
        &self,
        stale: &Credential,
    ) -> Result<Option<Credential>, AuthError> {
        if stale.source != TokenSource::GhCli {
            return Ok(None);
        }
        self.acquire(Acquire::Refresh {
            stale_generation: stale.generation,
        })
        .map(Some)
    }

    /// Every credential value known to this provider that must never appear
    /// in output: both env tokens (including the one not in use) and the last
    /// few gh-sourced tokens.
    pub(crate) fn known_secrets(&self) -> Vec<String> {
        let mut out: Vec<String> = [GITHUB_TOKEN_ENV, GH_TOKEN_ENV]
            .into_iter()
            .filter_map(|k| self.env_token(k))
            .collect();
        out.extend(self.lock().known.iter().map(|t| t.0.clone()));
        out
    }

    fn acquire(&self, mode: Acquire) -> Result<Credential, AuthError> {
        // Declared FIRST, before any lock binding: see InFlightGuard.
        let mut guard = InFlightGuard::unarmed(self);
        {
            let mut st = self.lock();
            let mut waited_from: Option<u64> = None;
            loop {
                let now = self.clock.now();
                if let Some(cached) = &st.cached {
                    let reusable = match mode {
                        Acquire::Current => true,
                        Acquire::Refresh { stale_generation } => {
                            cached.generation != stale_generation
                        }
                    };
                    if reusable {
                        return Ok(cached.clone());
                    }
                }
                // A caller that waited on an exec receives that exec's outcome.
                if let (Some(start), Some(miss)) = (waited_from, st.miss)
                    && st.generation != start
                    && st.cached.is_none()
                {
                    return Err(AuthError::NoCredentials { gh: miss.status });
                }
                if st.cached.is_none()
                    && let Some(miss) = st.miss
                    && let Ok(elapsed) = now.duration_since(miss.at)
                    && elapsed < GH_MISS_TTL
                {
                    let remaining = GH_MISS_TTL - elapsed;
                    let retry_in_secs =
                        remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
                    return Err(AuthError::NoCredentials {
                        gh: GhStatus::SuppressedByMissTtl { retry_in_secs },
                    });
                }
                if st.in_flight {
                    waited_from.get_or_insert(st.generation);
                    self.waiters.fetch_add(1, Ordering::SeqCst);
                    st = self.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
                    self.waiters.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                // Claim. Nothing that can panic runs between these two lines.
                st.in_flight = true;
                guard.arm(now);
                break;
            }
        } // st dropped here

        // No lock held; the runner may panic, in which case `guard` cleans up.
        let outcome = self.exec_gh();

        // `st` is declared after `guard`, so it drops (and poisons) first if
        // `clock.now()` panics; the guard then re-locks safely.
        let mut st = self.lock();
        let completed_at = self.clock.now();
        st.generation += 1;
        let result = match outcome {
            Ok(token) => {
                let cred = Credential {
                    token: token.clone(),
                    source: TokenSource::GhCli,
                    generation: st.generation,
                };
                st.cached = Some(cred.clone());
                st.miss = None;
                st.known.retain(|t| *t != token);
                st.known.push_back(token);
                while st.known.len() > KNOWN_GH_TOKENS {
                    st.known.pop_front();
                }
                Ok(cred)
            }
            Err(status) => {
                st.cached = None;
                st.miss = Some(GhMiss {
                    at: completed_at,
                    status,
                });
                Err(AuthError::NoCredentials { gh: status })
            }
        };
        st.in_flight = false;
        self.cv.notify_all();
        guard.disarm();
        drop(st);
        result
    }

    fn exec_gh(&self) -> Result<Token, GhStatus> {
        match self.runner.run("gh", &["auth", "token"], None) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Err(GhStatus::NotInstalled),
            Err(err) => Err(GhStatus::SpawnFailed { kind: err.kind() }),
            Ok(out) if !out.success() => Err(GhStatus::NotAuthenticated { code: out.code }),
            Ok(out) => {
                let token = out.stdout.trim();
                if token.is_empty() {
                    Err(GhStatus::EmptyOutput)
                } else {
                    Ok(Token(token.to_owned()))
                }
            }
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl CredentialProvider {
    /// Number of threads currently parked waiting for an in-flight gh exec.
    pub fn waiters(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }

    /// Whether a gh exec is currently claimed.
    pub fn in_flight(&self) -> bool {
        self.lock().in_flight
    }

    /// Whether a gh miss is currently recorded.
    pub fn has_miss(&self) -> bool {
        self.lock().miss.is_some()
    }
}
