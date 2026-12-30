//! Explicit offline composition. No activation, filesystem writes or adapter calls.
use super::*;
use crate::{board, runner_overrides, skills};
use roster::{Kind, ResolvedRoster};
use toml::{Table, Value};

mod origins;
pub(crate) mod snapshot;
mod source;
#[cfg(test)]
mod tests;
pub use origins::Origin;
pub use snapshot::{LiveBindings, ProfileSnapshot};
use source::Source;

type Map<T> = BTreeMap<String, T>;
type Names = Map<String>;
/// Outer keys are profile source IDs. Rows use the original role scopes.
pub type ScopedOverrides = Map<Vec<board::RunnerOverride>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    max_concurrent_turns: Option<usize>,
    turn_timeout_seconds: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    runtime: Option<Limits>,
    profile_version: u32,
    state_dir: PathBuf,
    #[serde(default)]
    checkouts: Map<PathBuf>,
    inline: Option<Table>,
    #[serde(default)]
    imports: Map<Import>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Import {
    file: Option<PathBuf>,
    checkout: Option<String>,
    repos: Names,
    trackers: Names,
    roles: Names,
    channels: Names,
    hooks: Names,
    schedules: Names,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Repo {
    pub base_branch: String,
    pub forge: ForgeConfig,
    pub commands: CommandsConfig,
    pub verify: VerifyConfig,
    pub tracker: Option<String>,
}

impl Default for Repo {
    fn default() -> Self {
        Self::from_config(Config::default(), None)
    }
}
impl Repo {
    fn from_config(c: Config, tracker: Option<String>) -> Self {
        Self {
            base_branch: c.base_branch,
            forge: c.forge,
            commands: c.commands,
            verify: c.verify,
            tracker,
        }
    }
}

/// Effective values may include private settings. Only origins and selected
/// metadata are safe to render. Bases for hooks and trackers are in origins.
#[derive(Default)]
pub struct ResolvedProfile {
    pub runtime: RuntimeConfig,
    pub skill_keys: Map<String>,
    pub state_dir: PathBuf,
    pub checkouts: Map<PathBuf>,
    pub repos: Map<Repo>,
    pub trackers: Map<TicketsConfig>,
    pub roster: ResolvedRoster,
    pub channels: Map<ChannelConfig>,
    pub hooks: Map<HookConfig>,
    pub schedules: Map<ScheduleConfig>,
    pub skills: Map<PathBuf>,
    pub origins: Map<Origin>,
    pins: LiveBindings,
    routing: Map<Vec<String>>,
}

impl ResolvedProfile {
    pub fn repo(&self, name: &str) -> Result<&Repo> {
        self.repos.get(name).context("unknown repository binding")
    }
    pub fn tracker(&self, name: &str) -> Result<&TicketsConfig> {
        self.trackers.get(name).context("unknown tracker binding")
    }
    pub fn tracker_config(&self, name: &str) -> Result<(PathBuf, Config)> {
        let mut tickets = self.tracker(name)?.clone();
        if tickets.project_lead.is_none() {
            tickets.project_lead = self
                .roster
                .iter()
                .find(|(_, r)| r.kind == Kind::ProjectLead && r.has_bare_instance())
                .map(|(n, _)| n.to_owned())
        }
        let root = self
            .origins
            .get(&format!("trackers.{name}"))
            .context("missing tracker origin")?
            .base
            .clone();
        Ok((
            root,
            Config {
                tickets,
                runtime: self.runtime.clone(),
                roster: Some(self.roster.clone()),
                channels: self.channels.clone(),
                ..Default::default()
            },
        ))
    }
    pub fn live_bindings(&self) -> LiveBindings {
        self.pins.clone()
    }
}

fn absolute(base: &Path, path: &Path) -> Result<PathBuf> {
    if path.as_os_str().to_string_lossy().trim().is_empty() {
        bail!("blank path")
    }
    Ok(base.join(path))
}

fn checked_file(path: &Path) -> Result<PathBuf> {
    if !path.is_file() {
        bail!("expected regular file")
    }
    Ok(path.canonicalize()?)
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    checked_file(path)?;
    let data = fs::read_to_string(path)?;
    Ok(toml::from_str(&data)?)
}

pub fn resolve_profile(path: &Path, runtime: &ScopedOverrides) -> Result<ResolvedProfile> {
    resolve_inner(path, runtime, false)
}
fn resolve_inner(path: &Path, runtime: &ScopedOverrides, live: bool) -> Result<ResolvedProfile> {
    let path = std::path::absolute(path)?;
    let base = path.parent().context("expected profile file")?;
    let profile: Profile = read(&path).with_context(|| {
        format!(
            "{}: check profile_version, state_dir and import tables (invalid file or TOML)",
            path.display()
        )
    })?;
    if profile.profile_version != 1 {
        bail!("expected profile_version = 1")
    }
    let mut out = ResolvedProfile {
        state_dir: snapshot::destination(
            &absolute(base, &profile.state_dir)
                .context("state_dir: provide a nonblank directory")?,
        )
        .context("state_dir: check directory and ancestors")?,
        ..Default::default()
    };
    let cap = profile
        .runtime
        .as_ref()
        .and_then(|r| r.max_concurrent_turns);
    let timeout = profile.runtime.and_then(|r| r.turn_timeout_seconds);
    for (field, set) in [
        ("max_concurrent_turns", cap.is_some()),
        ("turn_timeout_seconds", timeout.is_some()),
    ] {
        let k = format!("runtime.{field}");
        let mut origin = Origin::profile(&path, &k);
        if !set {
            origin.layer = "default";
        }
        out.origins.insert(k, origin);
    }
    if let Some(n) = cap {
        if n == 0 {
            bail!("runtime.max_concurrent_turns must be positive")
        }
        out.runtime.max_concurrent_turns = n;
    }
    if let Some(n) = timeout {
        if !(1..=MAX_TURN_TIMEOUT_SECONDS).contains(&n) {
            bail!("invalid runtime.turn_timeout_seconds")
        }
        out.runtime.turn_timeout_seconds = n;
    }
    out.pins.state(&path, &out.state_dir)?;
    out.origins
        .insert("state_dir".into(), Origin::profile(&path, "state_dir"));
    let mut roots = BTreeMap::new();
    for (name, relative) in profile.checkouts {
        let key = format!("checkouts.{name}");
        let root = absolute(base, &relative)
            .with_context(|| format!("{key}: provide a nonblank path"))?
            .canonicalize()
            .with_context(|| format!("{key}: provide an existing checkout"))?;
        if !is_valid_hook_name(&name)
            || crate::git::resolve_main_repo_root_with(&root, None)
                .ok()
                .as_ref()
                != Some(&root)
        {
            bail!("{key}: use a valid name and the main Git checkout root")
        }
        if let Some(old) = roots.insert(root.clone(), name.clone()) {
            bail!("{key} duplicates checkouts.{old}, use one binding")
        }
        out.origins
            .insert(key.clone(), Origin::profile(&path, &key));
        out.checkouts.insert(name, root);
    }
    let mut sources = vec![];
    if let Some(table) = profile.inline {
        sources.push(Source::team("inline", &path, table, None)?);
    }
    for (id, import) in profile.imports {
        if id == "inline" || !is_valid_hook_name(&id) {
            bail!("imports: choose a valid source ID other than inline")
        }
        let source = match (&import.file, &import.checkout) {
            (Some(file), None) => {
                let file = absolute(base, file)
                    .with_context(|| format!("imports.{id}.file: provide a path"))?;
                let table = read(&file).with_context(|| {
                    format!("imports.{id}.file: check {} and its TOML", file.display())
                })?;
                Source::team(&id, &file, table, Some(import))?
            }
            (None, Some(name)) => {
                let root = out
                    .checkouts
                    .get(name)
                    .with_context(|| format!("imports.{id}.checkout: missing checkouts.{name}"))?;
                if import.repos.get("default").is_some_and(|n| n != name) {
                    bail!("imports.{id}.repos.default must bind to {name}")
                }
                Source::checkout(&id, root, import)?
            }
            _ => bail!("imports.{id}: specify exactly one file or checkout"),
        };
        sources.push(source);
    }

    // Reserve destinations before resolving any references. Lookups below
    // always use the originating map, never the aggregate as a fallback.
    for src in &sources {
        src.reserve(&mut out)?;
    }
    for src in &sources {
        src.compose(&mut out, runtime, live)?;
    }
    if out.roster.iter().count() > 64 {
        bail!("roles: select at most 64 active roles")
    }
    roster::check_routes(&out.roster, &out.channels, &out.schedules, "profile")
        .context("channels/schedules: check reserved aliases, responders and route limits")?;
    Config {
        hooks: out.hooks.clone(),
        ..Default::default()
    }
    .validate_hooks("profile")
    .context("hooks: check names and aggregate limit")?;
    let leads: Vec<_> = out
        .roster
        .iter()
        .filter(|(_, r)| r.kind == Kind::ProjectLead && r.has_bare_instance())
        .map(|(name, _)| name.to_owned())
        .collect();
    let mut seen = std::collections::BTreeMap::new();
    for (name, t) in &mut out.trackers {
        if let Some(id) = &t.project_lead {
            anyhow::ensure!(
                leads.contains(id),
                "trackers.{name}.project_lead must select an enabled Project Lead"
            )
        } else if leads.len() > 1 {
            let origin = &out.origins[&format!("trackers.{name}")];
            let candidates: Vec<_> = leads
                .iter()
                .filter(|lead| out.origins[&format!("roles.{lead}")].source == origin.source)
                .collect();
            if let [lead] = candidates.as_slice() {
                t.project_lead = Some((*lead).clone())
            } else {
                bail!("trackers.{name}: select project_lead")
            }
        }
        // Keep imported settings intact while comparing effective routing.
        let mut comparable = t.clone();
        if let [lead] = leads.as_slice() {
            comparable.project_lead = Some(lead.clone());
        }
        if comparable.source == "github" {
            comparable.github.repo = comparable
                .github
                .repo
                .as_deref()
                .map(crate::tickets::identity::normalized_repo);
        } else if comparable.source == "linear" {
            comparable.linear.team_key = comparable
                .linear
                .team_key
                .map(|key| key.to_ascii_uppercase());
        }
        if let Some(other) = seen.insert(t.source_id(), comparable.clone()) {
            anyhow::ensure!(
                other == comparable,
                "conflicting bindings for trackers.{name}"
            )
        }
    }
    out.pins = snapshot::capture(&out)?;
    Ok(out)
}

fn mapped(map: &Names, key: &str, at: &str) -> Result<String> {
    map.get(key)
        .cloned()
        .with_context(|| format!("{at}: explicitly select the referenced definition"))
}

impl Source {
    fn compose(
        &self,
        out: &mut ResolvedProfile,
        runtime: &ScopedOverrides,
        live: bool,
    ) -> Result<()> {
        let sel = &self.sel;
        for (old, name) in &sel.trackers {
            let mut tracker = self.trackers[old].clone();
            tracker
                .validate_identity(true)
                .with_context(|| format!("trackers.{name}"))?;
            if let Some(lead) = &mut tracker.project_lead {
                *lead = mapped(&sel.roles, lead, &format!("trackers.{name}.project_lead"))?;
            }
            out.trackers.insert(name.clone(), tracker);
        }
        for (old, name) in &sel.repos {
            let mut repo = self.repos[old].clone();
            if !out.checkouts.contains_key(name) {
                bail!("imports.{}.repos.{old}: missing checkouts.{name}", self.id)
            }
            if let Some(t) = &mut repo.tracker {
                *t = mapped(
                    &sel.trackers,
                    t,
                    &format!("{}.repos.{old}.tracker", self.id),
                )?;
            }
            out.repos.insert(name.clone(), repo);
        }
        let rows = self
            .overrides(runtime)
            .with_context(|| format!("{}: check board.db and runner_overrides", self.id))?;
        for (old, name) in &sel.roles {
            let mut role = self.roster.get(old).unwrap().clone();
            let at = format!("{}.roles.{old}", self.id);
            if let Some(home) = &mut role.home {
                if !live && !home.is_dir() {
                    bail!("{at}.home: provide an existing directory")
                }
                *home = home.components().collect();
            }
            if let Some(prompt) = &role.prompt {
                let routes = self.check_text(prompt, &format!("{at}.prompt"), out)?;
                out.routing.insert(format!("roles.{name}"), routes);
            }
            if let Some(skill) = self
                .skill(old, &role)
                .with_context(|| format!("{at}.skill: check source path"))?
            {
                out.skill_keys.insert(
                    name.clone(),
                    role.skill.clone().unwrap_or_else(|| old.clone()),
                );
                out.skills.insert(name.clone(), skill);
            }
            let scopes = if role.kind == Kind::ProjectLead {
                vec![old.clone()]
            } else {
                runner_overrides::scopes_for_role(old)
            };
            if let Some(row) = scopes.iter().find_map(|s| rows.get(s)) {
                validate_runner_spec(&row.runner)
                    .with_context(|| format!("{at}: check runtime runner"))?;
                role.launch = runner_overrides::apply_override(&role.launch, Some(row)).0;
                if let Some(cfg) = &mut role.project_lead {
                    cfg.runner.clone_from(&role.launch.runner);
                    cfg.args.clone_from(&role.launch.args);
                    cfg.model.clone_from(&role.launch.model);
                    validate_director_options(cfg, &at)
                        .with_context(|| format!("{at}: incompatible runtime override"))?;
                }
                self.runtime_origins(out, name, &row.scope);
            }
            out.roster.roles.insert(name.clone(), role);
        }
        for (old, name) in &sel.channels {
            let mut channel = self.policy.channels[old].clone();
            if let Some(r) = &mut channel.responder {
                *r = mapped(
                    &sel.roles,
                    r,
                    &format!("{}.channels.{old}.responder", self.id),
                )?;
            }
            out.channels.insert(name.clone(), channel);
        }
        for (old, name) in &sel.schedules {
            let mut schedule = self.policy.schedules[old].clone();
            let at = format!("{}.schedules.{old}", self.id);
            if let Some(c) = &mut schedule.channel
                && !board::REPO_CHANNELS.contains(&c.as_str())
            {
                *c = mapped(&sel.channels, c, &format!("{at}.channel"))?;
            }
            if let Some(message) = &schedule.message {
                let routes = self.check_text(message, &format!("{at}.message"), out)?;
                out.routing.insert(format!("schedules.{name}"), routes);
            }
            out.schedules.insert(name.clone(), schedule);
        }
        for (old, name) in &sel.hooks {
            out.hooks
                .insert(name.clone(), self.policy.hooks[old].clone());
        }
        Ok(())
    }

    fn check_text(&self, text: &str, at: &str, out: &ResolvedProfile) -> Result<Vec<String>> {
        let mut routes = board::queries::parse_mentions(text);
        for token in &routes {
            let role = token.split(':').next().unwrap();
            if !matches!(role, "user" | "external" | "system" | "schedule")
                && !self.sel.roles.get(role).is_some_and(|n| n == role)
            {
                bail!("{at}: stale or ambiguous role mention, correct the text or deselect it")
            }
        }
        let stripped = board::queries::strip_markdown_code(text);
        for (pos, tail) in stripped.match_indices('#') {
            if stripped[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| !c.is_whitespace() && !"([>\"'".contains(c))
            {
                continue;
            }
            let token = stripped[pos + tail.len()..]
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
                .next()
                .unwrap();
            if !token.bytes().all(|c| c.is_ascii_digit())
                && (self.policy.channels.contains_key(token)
                    || out.origins.contains_key(&format!("channels.{token}")))
            {
                if !self.sel.channels.get(token).is_some_and(|n| n == token) {
                    bail!(
                        "{at}: stale or ambiguous channel reference, correct the text or deselect it"
                    )
                }
                routes.push(format!("#{token}"));
            }
        }
        routes.sort();
        routes.dedup();
        Ok(routes)
    }
}
