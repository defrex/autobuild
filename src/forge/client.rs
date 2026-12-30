//! Short-lived forge adapter client (`ab merge approve/complete`, `ab doctor`, mechanical PRs):
//! spawn → `initialize` → protocol/capability check → one RPC (`pr.get`, `pr.create`,
//! `pr.merge` or `forge.validate`) → `shutdown`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ab_forge_protocol::{
    EmptyParams, ForgeCapabilities, ForgeValidateResult, InitializeParams, InitializeResult,
    JsonRpcError, METHOD_FORGE_VALIDATE, METHOD_PR_CREATE, METHOD_PR_GET, METHOD_PR_MERGE,
    PROTOCOL_VERSION, PrCreateParams, PrCreateResult, PrGetParams, PrGetResult, PrMergeParams,
    PrMergeResult,
};
use anyhow::{Result, bail};

use super::{ForgeRpcError, ForgeText, build_forge_init_config, resolve_forge_command};
use crate::adapter_host::{self, AdapterCommand, HostLabel, InitInfo, SessionSpec};
use crate::config::Config;

/// Shared deadline of a short-lived session: `initialize` plus the operation (forge.md §4.5).
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Per-call bound on the `pr.merge` RPC itself, separate from the handshake's
/// [`DEFAULT_RPC_TIMEOUT`] (forge.md §4.5).
pub const PR_MERGE_RPC_TIMEOUT: Duration = ab_forge_protocol::PR_MERGE_TIMEOUT;

pub(crate) static FORGE_HOST: HostLabel = HostLabel {
    kind: "forge adapter",
    thread_prefix: "ab-forge",
    not_found_hint: "install the adapter binary or set `[forge].command = [...]` in autobuild.toml",
    rpc_error: forge_rpc_error,
};

fn forge_rpc_error(adapter: &str, err: JsonRpcError) -> anyhow::Error {
    ForgeRpcError::from_rpc(adapter, err).into()
}

impl InitInfo for InitializeResult {
    fn protocol_version(&self) -> u32 {
        self.protocol_version
    }
    fn adapter_name(&self) -> &str {
        &self.name
    }
    fn supports_watch(&self) -> bool {
        self.capabilities.watch
    }
}

pub(crate) fn initialize_params(repo_root: &Path, config: &Config) -> InitializeParams {
    InitializeParams {
        protocol_version: PROTOCOL_VERSION,
        repo_root: repo_root.display().to_string(),
        base_branch: config.base_branch.clone(),
        config: build_forge_init_config(config),
    }
}

/// Short-lived JSON-RPC client for one forge operation.
pub struct ForgeAdapterClient {
    repo_root: PathBuf,
    config: Config,
    cmd: AdapterCommand,
    timeout: Duration,
    merge_timeout: Duration,
    stop: Option<Arc<AtomicBool>>,
}

impl ForgeAdapterClient {
    /// Builds a client for `[forge]`; fails for `provider = "local"`.
    pub fn for_config(repo_root: &Path, config: &Config) -> Result<Self> {
        let Some(cmd) = resolve_forge_command(&config.forge)? else {
            bail!("ForgeAdapterClient cannot be constructed for `[forge].provider = \"local\"`");
        };
        Ok(Self {
            repo_root: repo_root.to_path_buf(),
            config: config.clone(),
            cmd,
            timeout: DEFAULT_RPC_TIMEOUT,
            merge_timeout: PR_MERGE_RPC_TIMEOUT,
            stop: None,
        })
    }

    /// Session deadline: `initialize` plus the operation (`pr.get`, `pr.create`,
    /// A pre-existing landing can only inherit authority for the exact requested head.
    pub(crate) fn merge_checked(&self, params: &PrMergeParams) -> Result<PrMergeResult> {
        use ab_forge_protocol::PrMergeStatus;
        let result = self.pr_merge(params)?;
        if result.status == PrMergeStatus::AlreadyMerged && result.head_sha.is_none() {
            // Older adapters report only the landing commit. Confirm the same PR and branches.
            let got = self.pr_get(&PrGetParams {
                pr_number: params.pr_number,
                pr_url: params.pr_url.clone(),
                ..Default::default()
            })?;
            anyhow::ensure!(
                got.pr.is_some_and(|pr| pr.merged
                    && params.pr_number.is_none_or(|n| n == pr.number)
                    && params.pr_url.as_ref().is_none_or(|u| u == &pr.url)
                    && params.expected_head_branch.as_ref() == Some(&pr.head_branch)
                    && params.expected_base_branch.as_ref() == Some(&pr.base_branch)
                    && !pr.head_sha.is_empty()
                    && pr.head_sha == params.head_sha),
                "cannot confirm merged PR at approved head"
            );
        } else if result
            .head_sha
            .as_ref()
            .is_some_and(|h| h.is_empty() || h != &params.head_sha)
        {
            bail!("forge reported a different head than the approved head");
        }
        Ok(result)
    }

    /// `forge.validate`), or only
    /// `initialize` for `pr.merge`.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Bound on the `pr.merge` RPC alone, measured from the start of the call.
    pub fn with_merge_timeout(mut self, timeout: Duration) -> Self {
        self.merge_timeout = timeout;
        self
    }

    pub fn merge_timeout(&self) -> Duration {
        self.merge_timeout
    }

    /// Makes the session stop-aware (see [`adapter_host::SessionStopped`]).
    pub fn with_stop(mut self, stop: Arc<AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    fn execute_session<R, F>(&self, op: F) -> Result<(InitializeResult, R)>
    where
        F: FnOnce(&InitializeResult, &adapter_host::SessionIo<'_>) -> Result<R>,
    {
        let init_params = initialize_params(&self.repo_root, &self.config);
        adapter_host::execute_session(
            SessionSpec {
                label: &FORGE_HOST,
                cmd: &self.cmd,
                repo_root: &self.repo_root,
                init_params: &init_params,
                protocol_version: PROTOCOL_VERSION,
                timeout: self.timeout,
                stop: self.stop.as_deref(),
            },
            op,
        )
    }

    /// `pr.get` (no capability gate).
    pub fn pr_get(&self, params: &PrGetParams) -> Result<PrGetResult> {
        let (_, res) =
            self.execute_session(|init, io| io.rpc(METHOD_PR_GET, params, &init.name))?;
        Ok(res)
    }

    /// The adapter's advertised capabilities (handshake only, no RPC). Lets a caller check
    /// `create_pr` before doing work that only makes sense if `pr.create` is available.
    pub fn capabilities(&self) -> Result<ForgeCapabilities> {
        let (_, caps) = self.execute_session(|init, _| Ok(init.capabilities.clone()))?;
        Ok(caps)
    }

    /// `pr.create`; requires `capabilities.create_pr`. Without it the host refuses before
    /// sending anything with a [`ForgeRpcError`] for which
    /// [`ForgeRpcError::is_unsupported_capability`] holds. Runs under the shared session deadline;
    /// the call is idempotent for an open `head -> base` PR, so a timeout is safe to retry.
    pub fn pr_create(&self, params: &PrCreateParams) -> Result<PrCreateResult> {
        let (_, res) = self.execute_session(|init, io| {
            if !init.capabilities.create_pr {
                return Err(ForgeRpcError {
                    adapter: init.name.clone(),
                    code: ab_forge_protocol::ERR_UNSUPPORTED_CAPABILITY,
                    message: "adapter does not support capability `create_pr`".to_string(),
                    data: None,
                }
                .into());
            }
            io.rpc(METHOD_PR_CREATE, params, &init.name)
        })?;
        Ok(res)
    }

    /// `pr.merge`; requires `capabilities.merge`. The handshake uses the session deadline; the
    /// merge RPC gets its own [`Self::merge_timeout`]. A timeout of either phase of the merge RPC
    /// is an [`adapter_host::RpcTimedOut`] for `pr.merge`: the merge may have landed.
    pub fn pr_merge(&self, params: &PrMergeParams) -> Result<PrMergeResult> {
        let (_, res) = self.execute_session(|init, io| {
            if !init.capabilities.merge {
                return Err(ForgeRpcError {
                    adapter: init.name.clone(),
                    code: ab_forge_protocol::ERR_UNSUPPORTED_CAPABILITY,
                    message: "adapter does not support capability `merge`; land locally with `ab merge approve <slug> --local`".to_string(),
                    data: None,
                }
                .into());
            }
            io.rpc_within(METHOD_PR_MERGE, params, &init.name, self.merge_timeout)
        })?;
        Ok(res)
    }

    /// `forge.validate`, degrading to `ok` + warning when the adapter lacks the capability.
    pub fn validate(&self) -> Result<(InitializeResult, ForgeValidateResult)> {
        self.execute_session(|init, io| {
            if !init.capabilities.validate {
                return Ok(ForgeValidateResult {
                    ok: true,
                    errors: Vec::new(),
                    warnings: vec![format!(
                        "forge adapter `{}` does not implement forge.validate; handshake succeeded",
                        ForgeText(&init.name)
                    )],
                });
            }
            io.rpc(METHOD_FORGE_VALIDATE, &EmptyParams {}, &init.name)
        })
    }
}
