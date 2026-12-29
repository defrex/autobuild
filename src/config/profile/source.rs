use super::*;

pub(super) struct Source {
    pub id: String,
    pub file: PathBuf,
    pub layout: Layout,
    pub primary: Table,
    pub local: Table,
    pub sel: Import,
    pub repos: Map<Repo>,
    pub trackers: Map<TicketsConfig>,
    pub roster: ResolvedRoster,
    pub policy: Config,
}

fn keys(table: &Table, allowed: &[&str]) -> Result<()> {
    if table.keys().any(|k| !allowed.contains(&k.as_str())) {
        bail!("unknown field")
    }
    Ok(())
}
fn fields(table: &Table, field: &str, allowed: &[&str]) -> Result<()> {
    if let Some(t) = table.get(field) {
        keys(t.as_table().context("expected table")?, allowed)?
    }
    Ok(())
}
fn entries<'a>(root: &'a Table, key: &str) -> Result<Vec<(&'a String, &'a Table)>> {
    let Some(value) = root.get(key) else {
        return Ok(vec![]);
    };
    value
        .as_table()
        .context("expected map")?
        .iter()
        .map(|(k, v)| {
            if !is_valid_hook_name(k) {
                bail!("invalid name")
            }
            Ok((k, v.as_table().context("expected table")?))
        })
        .collect()
}
fn identity<'a>(names: impl Iterator<Item = &'a String>) -> Names {
    names.map(|n| (n.clone(), n.clone())).collect()
}

impl Source {
    pub fn checkout(id: &str, root: &Path, sel: Import) -> Result<Self> {
        let layout = resolve_layout(root)
            .layout()
            .with_context(|| format!("imports.{id}: choose one primary in {}", root.display()))?;
        let file = layout.primary_path();
        checked_file(&file).with_context(|| format!("imports.{id}: provide {}", file.display()))?;
        if layout::is_present(&layout.local_path()) {
            checked_file(&layout.local_path())
                .with_context(|| format!("imports.{id}: check {LOCAL_CONFIG_LABEL}"))?;
        }
        let src = layout
            .read_sources()
            .with_context(|| format!("imports.{id}: check primary and local files"))?;
        let roster::Effective {
            primary,
            local,
            roster,
            policy,
        } = roster::resolve_sources(&src, root).with_context(|| {
            format!(
                "imports.{id}: check {} and restricted {} settings",
                file.display(),
                LOCAL_CONFIG_LABEL
            )
        })?;
        // Legacy Config defers runner validation until launch. Preview both
        // layers before any Board override can mask an invalid runner.
        if !primary.contains_key("role_version") {
            for (table, label) in [(&primary, src.primary_label), (&local, LOCAL_CONFIG_LABEL)] {
                let check = |section: &Value, key: &str| -> Result<()> {
                    if let Some(runner) = section.get("runner").and_then(Value::as_str) {
                        validate_runner_spec(runner)
                            .with_context(|| format!("imports.{id}: check {label} {key}.runner"))?;
                    }
                    Ok(())
                };
                if let Some(d) = table.get("director") {
                    check(d, "director")?;
                }
                if let Some(roles) = table.get("roles").and_then(Value::as_table) {
                    for (name, role) in roles {
                        check(role, &format!("roles.{name}"))?;
                    }
                }
            }
        }
        let repos = Map::from([(
            "default".into(),
            Repo::from_config(policy.clone(), Some("default".into())),
        )]);
        let mut tracker = policy.tickets.clone();
        if sel.trackers.contains_key("default") {
            tracker.resolve_checkout(root);
        }
        let trackers = Map::from([("default".into(), tracker)]);
        Ok(Self {
            id: id.into(),
            file,
            layout,
            primary,
            local,
            sel,
            repos,
            trackers,
            roster,
            policy,
        })
    }

    pub fn team(id: &str, file: &Path, primary: Table, selection: Option<Import>) -> Result<Self> {
        if primary.contains_key("director_migration") {
            bail!("director_migration is checkout only")
        }
        let base = file.parent().context("expected team file")?;
        let at = format!("{id} ({})", file.display());
        keys(
            &primary,
            &[
                "role_version",
                "intake_responder",
                "roles",
                "channels",
                "hooks",
                "schedules",
                "repos",
                "trackers",
            ],
        )
        .with_context(|| format!("{at}: check team sections"))?;
        for (group, allowed) in [
            ("hooks", KNOWN_HOOK_KEYS),
            ("channels", &["description", "responder", "enabled"][..]),
            (
                "schedules",
                &[
                    "cron", "channel", "message", "timezone", "missed", "enabled",
                ][..],
            ),
        ] {
            for (name, entry) in
                entries(&primary, group).with_context(|| format!("{at}: check {group}"))?
            {
                keys(entry, allowed)
                    .with_context(|| format!("{at}: check {group}.{name} fields"))?;
            }
        }
        let (roster, policy) = roster::versioned(&primary, base, id).with_context(|| {
            format!("{at}: check role_version = 1, roles, channels, schedules and hooks")
        })?;
        let mut trackers = Map::new();
        for (name, t) in
            entries(&primary, "trackers").with_context(|| format!("{at}: check trackers"))?
        {
            let label = format!("{at}: check trackers.{name}");
            keys(t, KNOWN_TICKETS_KEYS).context(label.clone())?;
            fields(t, "github", KNOWN_TICKETS_GITHUB_KEYS).context(label.clone())?;
            fields(t, "linear", KNOWN_TICKETS_LINEAR_KEYS).context(label.clone())?;
            let mut config = Config {
                tickets: Value::Table(t.clone()).try_into().context(label.clone())?,
                ..Default::default()
            };
            config.resolve_source_defaults();
            config.validate_policy(id).context(label)?;
            trackers.insert(name.clone(), config.tickets);
        }
        let mut repos = Map::new();
        for (name, t) in entries(&primary, "repos").with_context(|| format!("{at}: check repos"))? {
            let label = format!("{at}: check repos.{name}");
            fields(t, "commands", KNOWN_COMMANDS_KEYS).context(label.clone())?;
            fields(t, "verify", KNOWN_VERIFY_KEYS).context(label.clone())?;
            fields(t, "forge", KNOWN_FORGE_KEYS).context(label.clone())?;
            if let Some(forge) = t.get("forge").and_then(Value::as_table) {
                fields(forge, "github", KNOWN_FORGE_GITHUB_KEYS).context(label.clone())?;
            }
            let repo: Repo = Value::Table(t.clone()).try_into().context(label.clone())?;
            if repo
                .tracker
                .as_ref()
                .is_some_and(|k| !trackers.contains_key(k))
            {
                bail!("{label}.tracker references an unknown tracker")
            }
            Config {
                base_branch: repo.base_branch.clone(),
                forge: repo.forge.clone(),
                commands: repo.commands.clone(),
                verify: repo.verify.clone(),
                ..Default::default()
            }
            .validate_policy(id)
            .context(label)?;
            repos.insert(name.clone(), repo);
        }
        let sel = selection.unwrap_or_else(|| Import {
            repos: identity(repos.keys()),
            trackers: identity(trackers.keys()),
            roles: identity(roster.roles.keys()),
            channels: identity(
                policy
                    .channels
                    .iter()
                    .filter(|(_, v)| v.enabled)
                    .map(|(k, _)| k),
            ),
            hooks: identity(
                policy
                    .hooks
                    .iter()
                    .filter(|(_, v)| v.enabled)
                    .map(|(k, _)| k),
            ),
            schedules: identity(
                policy
                    .schedules
                    .iter()
                    .filter(|(_, v)| v.enabled)
                    .map(|(k, _)| k),
            ),
            ..Default::default()
        });
        Ok(Self {
            id: id.into(),
            file: file.into(),
            layout: Layout::new(base.into(), LayoutKind::Shared),
            primary,
            local: Table::new(),
            sel,
            repos,
            trackers,
            roster,
            policy,
        })
    }

    pub fn skill(&self, old: &str, role: &roster::ResolvedRole) -> Result<Option<PathBuf>> {
        let Some(key) = role
            .skill
            .as_deref()
            .or_else(|| role.prompt.is_none().then_some(old))
        else {
            return Ok(None);
        };
        let key = key.replace('\\', "/");
        let root = self.layout.repo_root();
        if key.contains('/') {
            let path = checked_file(&root.join(key))?;
            if !path.starts_with(root.canonicalize()?) {
                bail!("skill escapes source")
            }
            return Ok(Some(path));
        }
        let legacy_custom =
            !self.primary.contains_key("role_version") && self.policy.custom_role(old).is_some();
        let dir = if !legacy_custom && skills::ALL_ROLES.contains(&key.as_str()) {
            format!("ab-{key}")
        } else {
            key
        };
        Ok(Some(self.layout.skills_dir().join(dir).join("SKILL.md")))
    }

    pub fn overrides(&self, runtime: &ScopedOverrides) -> Result<Map<board::RunnerOverride>> {
        let mut rows = Map::new();
        let now = chrono::Utc::now();
        if let Some(input) = runtime.get(&self.id) {
            for row in input {
                if !row.is_pending()
                    && let Some(exp) = &row.expires_at
                    && chrono::DateTime::parse_from_rfc3339(exp)? <= now
                {
                    continue;
                }
                let mut row = row.clone();
                if row.scope == "director"
                    && let Some(n) = &self.roster.migrated
                {
                    row.scope = n.clone()
                }
                if rows.insert(row.scope.clone(), row).is_some() {
                    bail!("duplicate runtime scope")
                }
            }
        } else if self.sel.checkout.is_some() && !self.sel.roles.is_empty() {
            let db = board_db_path(self.layout.repo_root());
            match fs::symlink_metadata(&db) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(rows),
                Err(e) => return Err(e.into()),
                Ok(m) if !m.is_file() => bail!("expected regular board.db"),
                _ => {}
            }
            // SQLite can create a missing shared-memory file when opening
            // an orphaned WAL. Refuse that case rather than modifying a source.
            let wal = db.with_file_name("board.db-wal");
            if layout::is_present(&wal) {
                for sidecar in [wal, db.with_file_name("board.db-shm")] {
                    if !fs::symlink_metadata(sidecar)?.is_file() {
                        bail!("unsafe Board sidecar")
                    }
                }
            }
            let mut conn = board::open_read_only(&db)?;
            let tx = conn.transaction()?;
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master
                 WHERE type='table' AND name='runner_overrides')",
                [],
                |r| r.get(0),
            )?;
            if present {
                for scope in self.sel.roles.keys().map(String::as_str).chain(["default"]) {
                    let stored = if self.roster.migrated.as_deref() == Some(scope) {
                        "director"
                    } else {
                        scope
                    };
                    if let Some(mut row) =
                        board::Board::active_runner_override_tx(&tx, stored, &now.to_rfc3339())?
                    {
                        row.scope = scope.into();
                        rows.insert(scope.into(), row);
                    }
                }
            }
        }
        Ok(rows)
    }
}
