//! Checkout-only Director compatibility. Convert the public layer in isolation,
//! then prove the same transformation through both effective loaders.
use super::*;
use anyhow::ensure;
use roster::{Kind, ResolvedRoster};
use toml::{Table, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Marker {
    version: u32,
    pub project_lead: String,
    // In legacy serde, providing *any* roles table replaces the default map,
    // including its two Codex reviewer overrides.
    #[serde(default)]
    pub implicit_reviewers: bool,
}

pub(super) fn marker(root: &Table) -> Result<Option<Marker>> {
    let Some(value) = root.get("director_migration") else {
        return Ok(None);
    };
    let m: Marker = value.clone().try_into()?;
    ensure!(
        m.version == 1 && root.get("role_version").and_then(Value::as_integer) == Some(1),
        "director_migration requires version 1 and role_version = 1"
    );
    let roles = root
        .get("roles")
        .and_then(Value::as_table)
        .context("missing migrated roles")?;
    ensure!(
        (m.project_lead == "director" || !roles.contains_key("director"))
            && roles
                .values()
                .filter(|v| v.get("kind").and_then(Value::as_str) == Some("project-lead"))
                .count()
                == 1,
        "conflicting Director declarations"
    );
    Ok(Some(m))
}

impl Config {
    pub fn migrated_name(&self) -> Option<&str> {
        self.roster.as_ref()?.migrated.as_deref()
    }
    pub fn explicit_seed(&self) -> bool {
        self.roster.is_some() && self.migrated_name().is_none()
    }
    pub(crate) fn is_migrated_director(&self, i: &crate::board::instances::Instance) -> bool {
        self.migrated_name() == Some(&i.address)
            && i.kind == "director"
            && i.id == "director"
            && i.role == "director"
    }
    pub fn declared_role<'a>(&'a self, i: &'a crate::board::instances::Instance) -> &'a str {
        if i.kind == "director" && i.role == "director" && i.id == "director" {
            self.migrated_name().unwrap_or(&i.role)
        } else {
            &i.role
        }
    }
    pub fn stored_role<'a>(&self, name: &'a str) -> &'a str {
        if self.migrated_name() == Some(name) {
            "director"
        } else {
            name
        }
    }
}

fn translate(value: Option<&mut Value>, name: &str) {
    if let Some(v) = value
        && v.as_str() == Some("director")
    {
        *v = name.into()
    }
}
fn routes(root: &mut Table, name: &str) {
    translate(root.get_mut("intake_responder"), name);
    translate(
        root.get_mut("tickets")
            .and_then(|t| t.get_mut("project_lead")),
        name,
    );
    if let Some(ch) = root.get_mut("channels").and_then(Value::as_table_mut) {
        for (_, c) in ch {
            translate(c.get_mut("responder"), name)
        }
    }
}

pub(super) fn overlay(local: &mut Table, name: &str, file: &str) -> Result<()> {
    routes(local, name);
    let old = local.remove("director");
    if let Some(d) = &old {
        let checked = check_local_table(
            &Table::from_iter([("director".into(), d.clone())]),
            CONFIG_KEY_RULES,
            file,
        )?;
        type_check_local_overlay(&checked)?;
    }
    let roles = local
        .entry("roles")
        .or_insert_with(|| Table::new().into())
        .as_table_mut()
        .context("expected local roles")?;
    if let Some(dead) = roles.remove("director") {
        ensure!(
            dead.as_table().is_some_and(|t| t
                .keys()
                .all(|k| KNOWN_DIRECTOR_FALLBACK_KEYS.contains(&k.as_str()))),
            "use local [director] for Project Lead settings while director_migration is present"
        );
    }
    if let Some(d) = old {
        ensure!(
            !roles.contains_key(name),
            "choose one local Project Lead override, [director] or the new address"
        );
        roles.insert(name.into(), d);
    }
    Ok(())
}

pub(crate) struct Proposal {
    pub name: String,
    pub bytes: Vec<u8>,
}

fn equivalent(src: &ConfigSources, new: &[u8], root: &Path, name: &str) -> Result<()> {
    let mut old = roster::resolve_sources(src, root)?;
    let after = roster::resolve_sources(
        &ConfigSources {
            base: Some(new.to_vec()),
            ..src.clone()
        },
        root,
    )?;
    let director = old
        .roster
        .roles
        .remove("director")
        .context("missing Director")?;
    old.roster.roles.insert(name.into(), director);
    ensure!(
        old.roster.roles == after.roster.roles,
        "effective roles changed"
    );
    let mut policy = old.policy;
    policy.roles = Config::default().roles;
    policy.director = Default::default();
    ensure!(
        policy
            .intake_responder
            .as_deref()
            .is_none_or(|s| s == "director")
            && policy
                .tickets
                .project_lead
                .as_deref()
                .is_none_or(|s| s == "director"),
        "ambiguous legacy routing"
    );
    policy.intake_responder = Some(name.into());
    if policy.tickets.project_lead.is_some() {
        policy.tickets.project_lead = Some(name.into())
    }
    for c in policy.channels.values_mut() {
        if c.responder.as_deref() == Some("director") {
            c.responder = Some(name.into())
        }
    }
    ensure!(policy == after.policy, "effective checkout policy changed");
    Ok(())
}

// Use the parsed public document as a template. In particular, do not
// reserialize multiline commands, prompts or comments in unrelated sections.
fn render(src: &ConfigSources, doc: &Table, name: &str) -> Result<String> {
    use toml_edit::{DocumentMut, Item, TableLike};
    fn fill(dst: &mut dyn TableLike, source: &dyn TableLike) {
        for (k, v) in source.iter() {
            if let Some(existing) = dst.get_mut(k) {
                if let (Some(a), Some(b)) = (existing.as_table_like_mut(), v.as_table_like()) {
                    fill(a, b);
                } else if existing.as_str() == Some("director") && existing.as_str() != v.as_str() {
                    *existing = v.clone();
                }
            } else {
                dst.insert(k, v.clone());
            }
        }
    }
    let mut original =
        std::str::from_utf8(src.base.as_deref().unwrap_or_default())?.parse::<DocumentMut>()?;
    let mut candidate = toml::to_string_pretty(doc)?.parse::<DocumentMut>()?;
    let marker = candidate
        .remove("director_migration")
        .context("missing marker")?;
    original["director_migration"] =
        Item::Value(marker.into_value().map_err(|_| anyhow!("invalid marker"))?);
    let director = original.remove("director");
    if !original.contains_key("roles") {
        let mut roles = toml_edit::Table::new();
        roles.set_implicit(true);
        original["roles"] = Item::Table(roles);
    }
    let roles = original["roles"]
        .as_table_like_mut()
        .context("expected roles")?;
    roles.remove("director");
    if let Some(d) = director {
        roles.insert(name, d);
    }
    fill(original.as_table_mut(), candidate.as_table());
    let output = original.to_string();
    ensure!(
        output.parse::<Table>()? == *doc,
        "unexpected migration diff"
    );
    Ok(output)
}

pub(crate) fn plan(src: &ConfigSources, root: &Path, requested: Option<&str>) -> Result<Proposal> {
    let public = ConfigSources {
        local: None,
        ..src.clone()
    };
    let old = roster::resolve_sources(&public, root)?;
    let mut doc = old.primary;
    ensure!(!doc.contains_key("role_version"), "already versioned");
    let implicit = !doc.contains_key("roles");
    let mut roles = doc.remove("roles").unwrap_or_else(|| Table::new().into());
    let roles = roles.as_table_mut().context("invalid roles")?;
    let mut name = requested.unwrap_or("project-lead");
    validate_role_name(name, "project lead")?;
    if name != "director"
        && (name == "default"
            || roles.contains_key(name)
            || crate::skills::ALL_ROLES.contains(&name)
            || crate::skills::is_non_role_skill(name)
            || src
                .base
                .iter()
                .any(|raw| String::from_utf8_lossy(raw).contains(&format!("@{name}"))))
    {
        name = "director";
    }
    if name != "director"
        && let Some(raw) = &src.local
    {
        let local: Table = toml::from_str(std::str::from_utf8(raw)?)?;
        ensure!(
            local.get("roles").and_then(|t| t.get(name)).is_none()
                && !String::from_utf8_lossy(raw).contains(&format!("@{name}")),
            "ambiguous local address"
        );
    }
    let ignored = roles.remove("director");
    roles
        .entry("default")
        .or_insert_with(|| Table::new().into());
    let director = doc
        .remove("director")
        .unwrap_or_else(|| Table::new().into());
    roles.insert(name.into(), director);
    // Disabled custom declarations are absent from the active roster.
    let mut all = old.policy;
    for role in all.roles.values_mut() {
        if role.kind.is_some() {
            role.enabled = Some(true)
        }
    }
    for (key, r) in ResolvedRoster::legacy(&all, root).iter() {
        let address = if key == "director" { name } else { key };
        let t = roles
            .entry(address)
            .or_insert_with(|| Table::new().into())
            .as_table_mut()
            .context("invalid role")?;
        if implicit && let Some(runner) = all.roles.get(key).and_then(|r| r.runner.as_deref()) {
            t.insert("runner".into(), runner.into());
        }
        t.insert("kind".into(), Value::try_from(r.kind)?);
        if let Some(skill) = &r.skill {
            t.insert("skill".into(), skill.clone().into());
        }
        t.insert("allow".into(), Value::try_from(&r.allow)?);
        t.insert("instantiable".into(), r.instantiable.into());
        t.insert("assignment_only".into(), r.assignment_only.into());
        if r.home.is_some() {
            t.insert("home".into(), ".".into());
        }
        if r.kind == Kind::Specialist {
            t.insert("write_access".into(), r.write_access.into());
        }
    }
    doc.insert("roles".into(), roles.clone().into());
    routes(&mut doc, name);
    doc.insert("role_version".into(), 1.into());
    let mut mark = Table::new();
    mark.insert("project_lead".into(), name.into());
    mark.insert("version".into(), 1.into());
    if implicit {
        mark.insert("implicit_reviewers".into(), true.into());
    }
    doc.insert("director_migration".into(), mark.into());
    let mut output = render(src, &doc, name)?;
    if let Some(dead) = ignored {
        output.push_str("\n# Previously ignored [roles.director]\n");
        for line in toml::to_string(&dead)?.lines() {
            output.push_str(&format!("# {line}\n"));
        }
    }
    let bytes = output.into_bytes();
    equivalent(&public, &bytes, root, name)?;
    equivalent(src, &bytes, root, name)?;
    Ok(Proposal {
        name: name.into(),
        bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn implicit_reviewers_follow_legacy_map_replacement() {
        let src = ConfigSources {
            base: Some(b"[director]".to_vec()),
            local: Some(b"[roles.default]\nrunner='agy'".to_vec()),
            ..Default::default()
        };
        let p = plan(&src, Path::new("/test"), None).unwrap();
        assert_eq!(
            p.bytes,
            plan(
                &ConfigSources { local: None, ..src },
                Path::new("/test"),
                None
            )
            .unwrap()
            .bytes
        );
    }
    #[test]
    fn director_precedence_and_local_defaults() {
        let root = Path::new("/test");
        for base in [
            "",
            "[roles.default]\nmodel='big'\nargs=['--flag']\n[director]\nrunner='codex'\n[roles.director]\nrunner='claude'",
            "[roles.bot]\nkind='reactive'\nprompt='ping'\n[roles.off]\nkind='specialist'\nenabled=false",
        ] {
            let src = ConfigSources {
                base: Some(base.as_bytes().into()),
                local: Some(b"[director]\nargs=['PRIVATE']".to_vec()),
                ..Default::default()
            };
            let p = plan(&src, root, None).unwrap();
            assert_eq!(p.name, "project-lead");
            assert!(!String::from_utf8_lossy(&p.bytes).contains("PRIVATE"));
            let cfg = Config::from_sources_at(
                &ConfigSources {
                    base: Some(p.bytes),
                    ..src
                },
                &root.join(CONFIG_FILE),
            )
            .unwrap();
            let launch = cfg.resolve_role("project-lead");
            assert!(launch.model.is_none());
            assert_eq!(launch.args, ["PRIVATE"]);
        }
    }
}
