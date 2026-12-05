//! The per-session context built at `initialize` (no HTTP).

use std::path::Path;
use std::sync::{Arc, Mutex};

use ab_forge_protocol::InitializeParams;
use ab_github::{
    Clock, CommandRunner, EnvSource, GitHubApiError, GitHubClient, GitHubTransport, RepoError,
    RepoSlug, encode_path_segment, resolve_repo,
};
use serde_json::Value;

use crate::config::{AdapterConfig, ConfigReport};
use crate::error::AdapterError;

/// Per-session state. Repository and client failures are kept and surfaced
/// per call (and by `forge.validate`).
pub struct Ctx {
    pub cfg: AdapterConfig,
    pub report: ConfigReport,
    pub slug: Result<RepoSlug, RepoError>,
    pub client: Result<Arc<GitHubClient>, GitHubApiError>,
    pub clock: Arc<dyn Clock>,
    pub env: Arc<dyn EnvSource>,
    /// Memo of `GET /repos/{o}/{r}` (merge-method detection).
    pub repo_meta: Mutex<Option<Value>>,
}

/// A resolved repository plus client, ready for requests.
pub struct Repo<'a> {
    pub slug: &'a RepoSlug,
    pub client: &'a GitHubClient,
}

impl Repo<'_> {
    /// `/repos/{owner}/{name}` with both segments percent-encoded.
    pub fn base(&self) -> String {
        repo_base(self.slug)
    }
}

pub fn repo_base(slug: &RepoSlug) -> String {
    format!(
        "/repos/{}/{}",
        encode_path_segment(slug.owner()),
        encode_path_segment(slug.name())
    )
}

impl Ctx {
    pub fn new(
        params: &InitializeParams,
        env: Arc<dyn EnvSource>,
        runner: Arc<dyn CommandRunner>,
        clock: Arc<dyn Clock>,
        transport: Arc<dyn GitHubTransport>,
    ) -> Self {
        let (cfg, report) = AdapterConfig::from_init(params);
        let slug = resolve_repo(
            cfg.repo.as_deref(),
            Path::new(&params.repo_root),
            runner.as_ref(),
        );
        let client = GitHubClient::from_env(env.clone(), runner, clock.clone(), transport)
            .user_agent(format!("ab-forge-github/{}", crate::VERSION))
            .build()
            .map(Arc::new);
        Self {
            cfg,
            report,
            slug,
            client,
            clock,
            env,
            repo_meta: Mutex::new(None),
        }
    }

    /// `initialize` warnings: config warnings, config errors and repository /
    /// client resolution failures.
    pub fn init_warnings(&self) -> Vec<String> {
        let mut out = self.report.warnings.clone();
        if !self.report.errors.is_empty() {
            out.push(format!(
                "github forge configuration is invalid; pr.get/pr.merge are refused until fixed (run `ab init --validate`): {}",
                self.report.errors.join("; ")
            ));
        }
        if let Err(e) = &self.slug {
            out.push(format!(
                "github forge: cannot resolve the repository ({e}); set `[forge.github].repo` or add a GitHub `origin` remote"
            ));
        }
        if let Err(e) = &self.client {
            out.push(format!("github forge: cannot build the GitHub client: {e}"));
        }
        out
    }

    /// The repository and client, or the first resolution failure. Never
    /// performs HTTP.
    pub fn repo(&self) -> Result<Repo<'_>, AdapterError> {
        let slug = self
            .slug
            .as_ref()
            .map_err(|e| AdapterError::invalid_input(format!("github forge: {e}")))?;
        let client = self
            .client
            .as_ref()
            .map_err(|e| AdapterError::from_github(e, self.clock.now()))?;
        Ok(Repo {
            slug,
            client: client.as_ref(),
        })
    }

    /// [`Self::repo`] after refusing on configuration errors (`pr.*`).
    pub fn gate(&self) -> Result<Repo<'_>, AdapterError> {
        if !self.report.errors.is_empty() {
            return Err(AdapterError::invalid_input(format!(
                "github forge configuration is invalid (run `ab init --validate`): {}",
                self.report.errors.join("; ")
            )));
        }
        let repo = self.repo()?;
        repo.client
            .credentials()
            .current()
            .map_err(|e| AdapterError::auth(e.to_string()))?;
        Ok(repo)
    }

    pub fn map_err(&self, err: &GitHubApiError) -> AdapterError {
        AdapterError::from_github(err, self.clock.now())
    }
}
