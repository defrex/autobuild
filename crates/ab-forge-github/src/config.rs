//! Adapter configuration parsed from `initialize.params.config`.
//!
//! Configuration problems never fail `initialize`: they are reported as
//! [`ConfigReport::errors`] (which refuse `pr.get`/`pr.merge` with `-32002`
//! and fail `forge.validate`) or [`ConfigReport::warnings`].

use std::time::Duration;

use ab_forge_protocol::InitializeParams;

/// The merge methods accepted by `[forge.github].merge_method` and
/// `pr.merge.method`.
pub const MERGE_METHODS: [&str; 4] = ["auto", "merge", "squash", "rebase"];

/// Whether merging is done by the Director (`ab merge approve`) or by humans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergePolicy {
    Director,
    Human,
}

/// Validated adapter configuration.
#[derive(Clone, Debug)]
pub struct AdapterConfig {
    pub repo: Option<String>,
    pub repo_root: String,
    pub merge_policy: MergePolicy,
    pub poll_interval: Duration,
    pub merge_method: String,
    pub auto_merge: bool,
    pub delete_branch_on_merge: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigReport {
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl AdapterConfig {
    pub fn from_init(params: &InitializeParams) -> (Self, ConfigReport) {
        let mut report = ConfigReport::default();
        let cfg = &params.config;
        let merge_policy = match cfg.merge_policy.as_str() {
            "director" => MergePolicy::Director,
            "human" => MergePolicy::Human,
            other => {
                report.warnings.push(format!(
                    "[forge].merge_policy `{other}` is not \"director\" or \"human\"; treating it as \"director\""
                ));
                MergePolicy::Director
            }
        };
        let merge_method = cfg.adapter.merge_method.trim().to_ascii_lowercase();
        if !MERGE_METHODS.contains(&merge_method.as_str()) {
            report.errors.push(format!(
                "[forge.github].merge_method `{}` must be one of \"auto\", \"merge\", \"squash\", \"rebase\"",
                cfg.adapter.merge_method
            ));
        }
        let repo = cfg
            .adapter
            .repo
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        (
            Self {
                repo,
                repo_root: params.repo_root.clone(),
                merge_policy,
                poll_interval: Duration::from_secs(cfg.poll_interval_seconds.max(1)),
                merge_method,
                auto_merge: cfg.adapter.auto_merge,
                delete_branch_on_merge: cfg.adapter.delete_branch_on_merge,
            },
            report,
        )
    }
}

#[cfg(test)]
mod tests {
    use ab_forge_protocol::{ForgeAdapterConfig, ForgeInitConfig};

    use super::*;

    fn params(policy: &str, method: &str, poll: u64) -> InitializeParams {
        InitializeParams {
            protocol_version: 1,
            repo_root: "/r".into(),
            base_branch: "main".into(),
            config: ForgeInitConfig {
                merge_policy: policy.into(),
                poll_interval_seconds: poll,
                adapter: ForgeAdapterConfig {
                    repo: Some(" o/r ".into()),
                    merge_method: method.into(),
                    ..ForgeAdapterConfig::default()
                },
            },
        }
    }

    #[test]
    fn parses_and_reports() {
        let (cfg, report) = AdapterConfig::from_init(&params("human", "Squash", 0));
        assert_eq!(report, ConfigReport::default());
        assert_eq!(cfg.merge_policy, MergePolicy::Human);
        assert_eq!(cfg.merge_method, "squash");
        assert_eq!(
            cfg.poll_interval,
            Duration::from_secs(1),
            "clamped to >= 1s"
        );
        assert_eq!(cfg.repo.as_deref(), Some("o/r"));

        let (cfg, report) = AdapterConfig::from_init(&params("weird", "fast", 30));
        assert_eq!(cfg.merge_policy, MergePolicy::Director);
        assert_eq!(report.warnings.len(), 1, "{report:?}");
        assert_eq!(report.errors.len(), 1, "{report:?}");
        assert!(report.errors[0].contains("merge_method `fast`"));
    }
}
