//! Cross-module tests over the fake transport, fake runners and manual clock.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::client::GitHubClient;
use crate::sys::{CommandRunner, EnvSource};
use crate::testing::{FakeCommandRunner, FakeGitHubTransport, ManualClock, json_response};
use crate::transport::RawResponse;

mod auth;
mod b3;
mod client;

/// The in-use token in client tests (non-prefixed, so tests do not rely on
/// GitHub token-shape matching).
pub(crate) const TOKEN: &str = "test-token-Zq9SECRETzq9";
pub(crate) const T0: u64 = 1_700_000_000;
pub(crate) const BOUND: Duration = Duration::from_secs(5);

pub(crate) fn env(pairs: &[(&str, &str)]) -> Arc<dyn EnvSource> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Arc::new(map)
}

pub(crate) struct Harness {
    pub transport: Arc<FakeGitHubTransport>,
    pub runner: Arc<FakeCommandRunner>,
    pub clock: Arc<ManualClock>,
    pub client: GitHubClient,
}

impl Harness {
    pub fn with_env(pairs: &[(&str, &str)]) -> Self {
        let runner = Arc::new(FakeCommandRunner::new());
        Self::with_runner(pairs, runner.clone(), runner)
    }

    pub fn with_runner(
        pairs: &[(&str, &str)],
        runner_dyn: Arc<dyn CommandRunner>,
        runner: Arc<FakeCommandRunner>,
    ) -> Self {
        let transport = Arc::new(FakeGitHubTransport::new());
        let clock = Arc::new(ManualClock::at_epoch_secs(T0));
        let client =
            GitHubClient::from_env(env(pairs), runner_dyn, clock.clone(), transport.clone())
                .build()
                .expect("valid client");
        Self {
            transport,
            runner,
            clock,
            client,
        }
    }

    /// `GITHUB_TOKEN` = [`TOKEN`].
    pub fn new() -> Self {
        Self::with_env(&[("GITHUB_TOKEN", TOKEN)])
    }

    /// A gh-only harness (no env tokens).
    pub fn gh() -> Self {
        Self::with_env(&[])
    }
}

pub(crate) fn ok_json(value: Value) -> RawResponse {
    json_response(200, value)
}

pub(crate) fn reset_header(secs_from_t0: u64) -> String {
    (T0 + secs_from_t0).to_string()
}
