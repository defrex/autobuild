//! ADR 031 roster resolution.
use super::*;
use crate::skills;
use toml::{Table, Value};

#[cfg(test)]
mod tests;

/// Keep the source sparse, including unrelated settings and explicit empty tables.
/// Validate declarations on resolution, before applying any local overlay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RosterDocument(pub Table);

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    ProjectLead,
    BuildLead,
    Reactive,
    Specialist,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRole {
    pub kind: Kind,
    pub skill: Option<String>,
    pub prompt: Option<String>,
    pub description: Option<String>,
    pub max_turns_per_hour: Option<u16>,
    pub allow: Vec<String>,
    pub write_access: bool,
    pub instantiable: bool,
    pub assignment_only: bool,
    pub home: Option<PathBuf>,
    pub launch: ResolvedRoleRunner,
    /// Includes the effective primary launch settings, after inheritance.
    pub project_lead: Option<DirectorConfig>,
}

impl ResolvedRole {
    pub fn has_bare_instance(&self) -> bool {
        !self.assignment_only && self.home.is_some()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedRoster {
    pub(super) roles: BTreeMap<String, ResolvedRole>,
    /// Checkout-only mapping. Profiles import the role without this alias.
    pub(crate) migrated: Option<String>,
}

impl ResolvedRoster {
    pub fn get(&self, address: &str) -> Option<&ResolvedRole> {
        self.roles.get(address)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &ResolvedRole)> {
        self.roles
            .iter()
            .map(|(address, role)| (address.as_str(), role))
    }

    pub fn validate_for_build(&self, owner: &str) -> Result<()> {
        if !self
            .get(owner)
            .is_some_and(|r| r.kind == Kind::ProjectLead && r.has_bare_instance())
        {
            bail!("roles.{owner} must be an active Project Lead with a home");
        }
        if !self
            .get("lead")
            .is_some_and(|r| r.kind == Kind::BuildLead && r.instantiable)
        {
            bail!("roles.lead must be an active, instantiable Build Lead");
        }
        Ok(())
    }

    pub fn from_sources(src: &ConfigSources, checkout: &Path) -> Result<Self> {
        Ok(resolve_sources(src, checkout)?.roster)
    }

    pub(super) fn legacy(config: &Config, checkout: &Path) -> Self {
        let mut roster = Self::default();
        let custom = config
            .roles
            .iter()
            .filter(|(_, r)| r.kind.is_some() && r.enabled != Some(false))
            .map(|(n, _)| n.as_str());
        for name in skills::ALL_ROLES.iter().copied().chain(custom) {
            let role = config.custom_role(name).cloned().unwrap_or_default();
            let kind = match role.kind {
                Some(RoleKind::Reactive) => Kind::Reactive,
                Some(RoleKind::Specialist) => Kind::Specialist,
                None if name == "director" => Kind::ProjectLead,
                None if name == "lead" => Kind::BuildLead,
                None => Kind::Specialist,
            };
            let assigned = matches!(kind, Kind::Specialist | Kind::BuildLead);
            let allow = match kind {
                Kind::ProjectLead => vec!["*".into()],
                Kind::BuildLead => vec!["spawn".into()],
                _ => role.allow.unwrap_or_default(),
            };
            roster.roles.insert(
                name.into(),
                ResolvedRole {
                    kind,
                    allow,
                    skill: if role.kind.is_none() {
                        Some(name.into())
                    } else {
                        role.skill
                    },
                    prompt: role.prompt,
                    description: role.description,
                    max_turns_per_hour: role.max_turns_per_hour,
                    write_access: role
                        .write_access
                        .unwrap_or_else(|| skills::specialist_requires_write_access(name)),
                    instantiable: assigned,
                    assignment_only: assigned,
                    home: (!assigned).then(|| checkout.to_owned()),
                    launch: config.resolve_role(name),
                    project_lead: (kind == Kind::ProjectLead).then(|| config.director.clone()),
                },
            );
        }
        roster
    }
}

impl RosterDocument {
    pub fn generated(project_lead: &str) -> Result<Self> {
        let mut root = toml::toml! {
            role_version = 1
            [roles.default]
            runner = "claude"
            home = "."
            [roles.lead]
            kind = "build-lead"
            skill = "lead"
            allow = ["spawn"]
            assignment_only = true
            instantiable = true
        };
        let roles = root.get_mut("roles").unwrap().as_table_mut().unwrap();
        for &name in skills::SPECIALIST_ROLES {
            let mut specialist = toml::toml! {
                kind = "specialist"
                assignment_only = true
                instantiable = true
            };
            specialist.insert("skill".into(), name.into());
            specialist.insert(
                "write_access".into(),
                skills::specialist_requires_write_access(name).into(),
            );
            if matches!(name, "plan-reviewer" | "code-reviewer") {
                specialist.insert("runner".into(), "codex".into());
            }
            roles.insert(name.into(), specialist.into());
        }
        if roles.contains_key(project_lead) {
            bail!("roles.{project_lead} conflicts with the generated roster");
        }
        roles.insert(
            project_lead.into(),
            toml::toml! {
                kind = "project-lead"
                mode = "reactive"
                skill = "director"
                allow = ["briefing", "builds", "merge", "spawn", "runners", "timezone"]
            }
            .into(),
        );
        let doc = Self(root);
        doc.resolve(Path::new("."))?
            .validate_for_build(project_lead)?;
        Ok(doc)
    }

    pub fn resolve(&self, checkout: &Path) -> Result<ResolvedRoster> {
        resolve(&self.0, checkout, CONFIG_FILE)
    }
}

pub(super) fn parse(bytes: &[u8], file: &str) -> Result<Table> {
    let raw = std::str::from_utf8(bytes).with_context(|| format!("{file}: invalid UTF-8"))?;
    toml::from_str(raw).map_err(|e| anyhow!("{file}: {e}"))
}

// Structural fields stay in the primary. Other sections retain the existing
// local policy. Merge partial fallback tables before checking required fields.
pub(super) fn local_roles(mut local: Table, base: &Table, primary: &str) -> Result<Table> {
    for key in ["role_version", "director", "director_migration"] {
        if local.contains_key(key) {
            bail!("{LOCAL_CONFIG_LABEL}: forbidden {key}");
        }
    }
    let roles = local.remove("roles");
    let mut overlay = check_local_table(&local, CONFIG_KEY_RULES, primary)?;
    type_check_local_overlay(&overlay)?;
    if let Some(roles) = roles {
        let entries = roles
            .as_table()
            .context(".autobuild/local.toml: expected roles table")?;
        for (name, value) in entries {
            let path = format!("{LOCAL_CONFIG_LABEL}: roles.{name}");
            let Some(declared) = base.get("roles").and_then(|r| r.get(name)) else {
                bail!("{path} is undeclared");
            };
            let project = declared.get("kind").and_then(Value::as_str) == Some("project-lead");
            for key in value
                .as_table()
                .with_context(|| format!("{path} must be a table"))?
                .keys()
            {
                if !(KNOWN_DIRECTOR_FALLBACK_KEYS.contains(&key.as_str())
                    || project && KNOWN_DIRECTOR_KEYS.contains(&key.as_str()))
                {
                    bail!("{path}.{key} cannot be overridden");
                }
            }
        }
        overlay.insert("roles".into(), roles);
    }
    Ok(overlay)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    runner: Option<String>,
    model: Option<String>,
    args: Option<Vec<String>>,
    home: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    kind: Kind,
    skill: Option<String>,
    prompt: Option<String>,
    description: Option<String>,
    max_turns_per_hour: Option<u16>,
    allow: Option<Vec<String>>,
    write_access: Option<bool>,
    #[serde(default)]
    instantiable: bool,
    #[serde(default)]
    assignment_only: bool,
    enabled: Option<bool>,
}

fn decode<T: serde::de::DeserializeOwned>(value: Value, path: &str) -> Result<T> {
    value.try_into().map_err(|err| anyhow!("{path}: {err}"))
}

fn launch(table: &mut Table, path: &str) -> Result<Launch> {
    let mut fields = Table::new();
    for key in ["runner", "model", "args", "home"] {
        if let Some(value) = table.remove(key) {
            fields.insert(key.into(), value);
        }
    }
    let launch: Launch = decode(fields.into(), path)?;
    if let Some(runner) = &launch.runner {
        validate_runner_spec(runner).with_context(|| format!("{path}.runner"))?;
    }
    if launch.home.as_ref().is_some_and(|h| h.trim().is_empty()) {
        bail!("{path}.home must not be blank");
    }
    Ok(launch)
}

fn resolve(root: &Table, checkout: &Path, file: &str) -> Result<ResolvedRoster> {
    if root.get("role_version").and_then(Value::as_integer) != Some(1) {
        bail!("{file}: unsupported role_version (expected 1)");
    }
    if root.contains_key("director") {
        bail!("{file}: [director] conflicts with role_version");
    }
    let mut roles: BTreeMap<String, Table> = section(root, "roles", file)?;
    let mut default = roles.remove("default").unwrap_or_default();
    let defaults = launch(&mut default, &format!("{file}: roles.default"))?;
    if let Some(key) = default.keys().next() {
        bail!("{file}: invalid roles.default.{key}");
    }
    let mut roster = ResolvedRoster {
        migrated: migration::marker(root)?.map(|m| m.project_lead),
        ..Default::default()
    };
    let isolated = Launch::default();
    for (name, table) in roles {
        let defaults = if roster.migrated.as_ref() == Some(&name) {
            &isolated
        } else {
            &defaults
        };
        let path = format!("{file}: roles.{name}");
        validate_role_name(&name, &path)?;
        if skills::is_non_role_skill(&name) {
            bail!("{path}: reserved reference skill");
        }
        if let Some(role) = resolve_role(table, defaults, checkout, &path)? {
            roster.roles.insert(name, role);
        }
    }
    if let Some(n) = &roster.migrated
        && !roster.get(n).is_some_and(|r| {
            r.project_lead.is_some() && r.home.as_deref() == Some(checkout) && r.has_bare_instance()
        })
    {
        bail!("migration requires a bare checkout Project Lead")
    }
    let channels = section(root, "channels", file)?;
    let schedules = section(root, "schedules", file)?;
    check_routes(&roster, &channels, &schedules, file)?;
    Ok(roster)
}

pub(super) fn check_routes(
    roster: &ResolvedRoster,
    channels: &BTreeMap<String, ChannelConfig>,
    schedules: &BTreeMap<String, ScheduleConfig>,
    file: &str,
) -> Result<()> {
    validate_routes(schedules, channels, file, |name, channel| {
        let Some(target) = &channel.responder else {
            return Ok(());
        };
        if channel.enabled
            && !roster.get(target).is_some_and(|r| {
                r.has_bare_instance() && matches!(r.kind, Kind::Reactive | Kind::ProjectLead)
            })
        {
            bail!(
                "{file}: channels.{name}.responder requires an active reactive role or Project Lead with a home, got {target}"
            );
        }
        Ok(())
    })?;
    for (name, schedule) in schedules {
        if schedule.enabled
            && schedule
                .channel
                .as_ref()
                .and_then(|c| channels.get(c))
                .is_some_and(|c| !c.enabled)
        {
            bail!("{file}: schedules.{name}.channel is disabled");
        }
    }
    Ok(())
}

fn section<T: serde::de::DeserializeOwned + Default>(
    root: &Table,
    key: &str,
    file: &str,
) -> Result<T> {
    match root.get(key) {
        None => Ok(T::default()),
        Some(value) => decode(value.clone(), &format!("{file}: {key}")),
    }
}

fn resolve_role(
    mut table: Table,
    defaults: &Launch,
    checkout: &Path,
    path: &str,
) -> Result<Option<ResolvedRole>> {
    let specific = launch(&mut table, path)?;
    let launch = ResolvedRoleRunner {
        runner: specific
            .runner
            .or_else(|| defaults.runner.clone())
            .unwrap_or_else(|| "claude".into()),
        model: specific.model.or_else(|| defaults.model.clone()),
        args: specific
            .args
            .or_else(|| defaults.args.clone())
            .unwrap_or_default(),
    };
    let project_lead = if table.get("kind").and_then(Value::as_str) == Some("project-lead") {
        let mut options = Table::new();
        for &key in KNOWN_DIRECTOR_KEYS {
            if let Some(value) = table.remove(key) {
                options.insert(key.into(), value);
            }
        }
        if let Some(value) = options.get("fallback") {
            let fallback = value
                .as_table()
                .with_context(|| format!("{path}.fallback must be a table"))?;
            for key in fallback.keys() {
                if !KNOWN_DIRECTOR_FALLBACK_KEYS.contains(&key.as_str()) {
                    bail!("{path}.fallback.{key} is unknown");
                }
            }
        }
        let mut config: DirectorConfig = decode(options.into(), path)?;
        config.runner.clone_from(&launch.runner);
        config.model.clone_from(&launch.model);
        config.args.clone_from(&launch.args);
        validate_director_options(&config, path)?;
        Some(config)
    } else {
        None
    };
    let role: Declaration = decode(table.into(), path)?;
    if role.assignment_only && specific.home.is_some() {
        bail!("{path}.home conflicts with assignment_only");
    }
    if role.kind != Kind::Specialist && role.write_access.is_some()
        || role.kind != Kind::Reactive && role.max_turns_per_hour.is_some()
    {
        bail!("{path}: invalid kind-specific fields");
    }
    validate_role_limits(role.max_turns_per_hour, role.allow.as_deref(), path)?;
    if let Some(skill) = &role.skill {
        skills::validate_custom_skill(skill).with_context(|| format!("{path}.skill"))?;
        if skill.trim().is_empty()
            || skills::NON_ROLE_SKILLS.contains(&skill.as_str())
            || skill.split(['/', '\\']).any(skills::is_non_role_skill)
        {
            bail!("{path}.skill is blank or references a non-role skill");
        }
    }
    if role.enabled == Some(false) {
        return Ok(None);
    }
    let home = if role.assignment_only {
        None
    } else {
        specific.home.as_ref().or(defaults.home.as_ref()).map(|h| {
            if h == "." {
                checkout.to_owned()
            } else {
                checkout.join(h)
            }
        })
    };
    Ok(Some(ResolvedRole {
        kind: role.kind,
        skill: role.skill,
        prompt: role.prompt,
        description: role.description,
        max_turns_per_hour: role.max_turns_per_hour,
        allow: role.allow.unwrap_or_default(),
        write_access: role.write_access.unwrap_or(false),
        instantiable: role.instantiable,
        assignment_only: role.assignment_only,
        home,
        launch,
        project_lead,
    }))
}

pub(super) struct Effective {
    pub roster: ResolvedRoster,
    pub policy: Config,
    pub primary: Table,
    pub local: Table,
}

pub(super) fn resolve_sources(src: &ConfigSources, checkout: &Path) -> Result<Effective> {
    let file = src.primary_label;
    let primary = parse(src.base.as_deref().unwrap_or_default(), file)?;
    let marker = migration::marker(&primary)?;
    if !primary.contains_key("role_version") {
        let policy = Config::legacy_sources(src, &checkout.join(file))?;
        let roster = ResolvedRoster::legacy(&policy, checkout);
        let local = src
            .local
            .as_deref()
            .map(|raw| local_overlay(raw, file))
            .transpose()?
            .unwrap_or_default();
        return Ok(Effective {
            roster,
            policy,
            primary,
            local,
        });
    }
    let (mut roster, mut policy) = versioned(&primary, checkout, file)?;
    let mut local = Table::new();
    if let Some(raw) = &src.local {
        let mut layer = parse(raw, LOCAL_CONFIG_LABEL)?;
        let mut merged = primary.clone();
        if let Some(m) = marker {
            if m.implicit_reviewers && layer.contains_key("roles") {
                for reviewer in ["code-reviewer", "plan-reviewer"] {
                    if let Some(role) = merged
                        .get_mut("roles")
                        .and_then(|rs| rs.get_mut(reviewer))
                        .and_then(Value::as_table_mut)
                        && role.get("runner").and_then(Value::as_str) == Some("codex")
                    {
                        role.remove("runner");
                    }
                }
            }
            migration::overlay(&mut layer, &m.project_lead, file)?;
        }
        local = local_roles(layer, &primary, file)?;
        merge_tables(&mut merged, local.clone());
        (roster, policy) = versioned(&merged, checkout, LOCAL_CONFIG_LABEL)?;
    }
    Ok(Effective {
        roster,
        policy,
        primary,
        local,
    })
}

pub(super) fn versioned(root: &Table, base: &Path, file: &str) -> Result<(ResolvedRoster, Config)> {
    let roster = resolve(root, base, file)?;
    reject_unsupported_hook_keys(root, file)?;
    let mut policy = root.clone();
    policy.remove("roles");
    policy.remove("role_version");
    policy.remove("director_migration");
    let mut policy: Config = decode(policy.into(), file)?;
    policy.resolve_source_defaults();
    policy.validate_policy(file)?;
    if let Some(name) = &policy.tickets.project_lead
        && !roster
            .get(name)
            .is_some_and(|r| r.kind == Kind::ProjectLead && r.has_bare_instance())
    {
        bail!("{file}: tickets.project_lead must select an enabled Project Lead")
    }
    if let Some(name) = &policy.intake_responder {
        if !roster.get(name).is_some_and(|r| {
            matches!(r.kind, Kind::Reactive | Kind::ProjectLead) && r.has_bare_instance()
        }) {
            bail!("{file}: intake_responder must select a bare reactive role or Project Lead")
        }
    } else {
        let mut leads = roster
            .iter()
            .filter(|(_, r)| r.kind == Kind::ProjectLead && r.has_bare_instance());
        if let Some((name, _)) = leads.next()
            && leads.next().is_none()
        {
            policy.intake_responder = Some(name.into())
        }
    }
    Ok((roster, policy))
}
