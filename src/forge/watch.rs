//! Long-lived forge adapter watch handle (Supervisor push events + acknowledged
//! `watch.set_tracked`).

use std::fmt;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use ab_forge_protocol::{
    ForgeEvent, InitializeResult, METHOD_WATCH_SET_TRACKED, PROTOCOL_VERSION, TrackedBuild,
    WatchSetTrackedParams, WatchSetTrackedResult, WatchStartParams,
};
use anyhow::{Result, bail};

use super::client::{FORGE_HOST, initialize_params};
use super::{ForgeText, resolve_forge_command};
use crate::adapter_host::{StderrCallback, WatchCallError, WatchHandle, WatchItem, WatchSpec};
use crate::config::Config;

/// Items emitted by [`ForgeWatchHandle::events`].
pub type ForgeWatchItem = WatchItem<ForgeEvent>;

/// Returned when the adapter declares `capabilities.watch = false`.
#[derive(Debug, Clone)]
pub struct ForgeWatchUnsupportedError {
    pub adapter_name: String,
}

impl fmt::Display for ForgeWatchUnsupportedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "forge adapter `{}` does not support capability `watch`",
            ForgeText(&self.adapter_name)
        )
    }
}

impl std::error::Error for ForgeWatchUnsupportedError {}

fn watch_unsupported(adapter_name: String) -> anyhow::Error {
    ForgeWatchUnsupportedError { adapter_name }.into()
}

/// Error from [`ForgeWatchHandle::set_tracked`].
#[derive(Debug, Clone)]
pub enum SetTrackedError {
    Call(WatchCallError),
    /// The acknowledgement did not decode as `WatchSetTrackedResult`.
    Decode(String),
}

impl fmt::Display for SetTrackedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Call(err) => write!(f, "{err}"),
            Self::Decode(msg) => write!(f, "invalid `watch.set_tracked` acknowledgement: {msg}"),
        }
    }
}

pub struct ForgeWatchHandle {
    init: InitializeResult,
    inner: WatchHandle<ForgeEvent>,
}

impl ForgeWatchHandle {
    /// `initialize` → capability check → `watch.start {tracked}`; the handshake observes `stop`.
    pub fn start(
        repo_root: &Path,
        config: &Config,
        tracked: Vec<TrackedBuild>,
        rpc_timeout: Duration,
        stderr_cb: Option<StderrCallback>,
        stop: Option<&AtomicBool>,
    ) -> Result<Self> {
        let Some(cmd) = resolve_forge_command(&config.forge)? else {
            bail!("ForgeWatchHandle cannot be started for `[forge].provider = \"local\"`");
        };
        let init_params = initialize_params(repo_root, config);
        let (inner, init) = WatchHandle::start(
            WatchSpec {
                cmd: &cmd,
                repo_root,
                init_params: &init_params,
                watch_start_params: &WatchStartParams { tracked },
                protocol_version: PROTOCOL_VERSION,
                rpc_timeout,
                stderr_cb,
                stop,
                unsupported: watch_unsupported,
                validate_init: None,
            },
            &FORGE_HOST,
            ForgeEvent::from_notification,
        )?;
        Ok(Self { init, inner })
    }

    pub fn init_info(&self) -> &InitializeResult {
        &self.init
    }

    pub fn events(&self) -> &mpsc::Receiver<ForgeWatchItem> {
        self.inner.events()
    }

    /// Sends `watch.set_tracked` and waits (bounded, stop-aware) for the adapter's own answer.
    /// Never returns `Ok` before the adapter acknowledges.
    pub fn set_tracked(
        &self,
        tracked: Vec<TrackedBuild>,
        ack_timeout: Duration,
        stop: &AtomicBool,
    ) -> std::result::Result<WatchSetTrackedResult, SetTrackedError> {
        let raw = self
            .inner
            .call(
                METHOD_WATCH_SET_TRACKED,
                &WatchSetTrackedParams { tracked },
                ack_timeout,
                stop,
            )
            .map_err(SetTrackedError::Call)?;
        serde_json::from_value(raw).map_err(|e| SetTrackedError::Decode(e.to_string()))
    }

    pub fn stop(self) {
        self.inner.stop();
    }
}
