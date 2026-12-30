use super::*;

#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct Origin {
    pub source: String,
    pub file: PathBuf,
    pub key: String,
    pub layer: &'static str,
    pub base: PathBuf,
}

impl Origin {
    pub(super) fn profile(path: &Path, key: &str) -> Self {
        Self {
            source: "profile".into(),
            file: path.into(),
            key: key.into(),
            layer: "primary",
            base: path.parent().unwrap().into(),
        }
    }
}

fn has(table: &Table, path: &str) -> bool {
    let mut parts = path.split('.');
    let mut value = table.get(parts.next().unwrap());
    for part in parts {
        value = value.and_then(|v| v.get(part))
    }
    value.is_some()
}

impl Source {
    fn origin(&self, key: &str) -> Origin {
        let base = self.layout.repo_root();
        let local = has(&self.local, key);
        Origin {
            source: self.id.clone(),
            file: if local {
                self.layout.local_path()
            } else {
                self.file.clone()
            },
            key: if self.id == "inline" {
                format!("inline.{key}")
            } else {
                key.into()
            },
            layer: if local {
                "local"
            } else if has(&self.primary, key) {
                "primary"
            } else {
                "default"
            },
            base: base.into(),
        }
    }

    pub fn runtime_origins(&self, out: &mut ResolvedProfile, name: &str, scope: &str) {
        for field in KNOWN_DIRECTOR_FALLBACK_KEYS {
            let mut origin = self.origin(&format!("runner_overrides.{scope}.{field}"));
            origin.layer = "runtime";
            origin.file = board_db_path(self.layout.repo_root());
            out.origins.insert(format!("roles.{name}.{field}"), origin);
        }
    }

    pub fn reserve(&self, out: &mut ResolvedProfile) -> Result<()> {
        let checkout = self.sel.checkout.is_some();
        out.pins.source(self)?;
        for (group, names) in [
            ("repos", &self.sel.repos),
            ("trackers", &self.sel.trackers),
            ("roles", &self.sel.roles),
            ("schedules", &self.sel.schedules),
            ("channels", &self.sel.channels),
            ("hooks", &self.sel.hooks),
        ] {
            for (old, name) in names {
                let key = format!("{group}.{name}");
                let legacy_role = group == "roles" && !self.primary.contains_key("role_version");
                let director = legacy_role && old == "director";
                let from = if director {
                    "director".to_owned()
                } else {
                    format!("{group}.{old}")
                };
                let at = format!("{}.{} ({})", self.id, from, self.file.display());
                if !is_valid_hook_name(name)
                    || group == "roles"
                        && (name == "default"
                            || skills::is_non_role_skill(name)
                            || validate_role_name(name, "profile").is_err())
                {
                    bail!("{at}: choose a valid unreserved alias for {key}")
                }
                let active = match group {
                    "repos" => self.repos.contains_key(old),
                    "trackers" => self.trackers.contains_key(old),
                    "roles" => self.roster.get(old).is_some(),
                    "channels" => self.policy.channels.get(old).is_some_and(|v| v.enabled),
                    "schedules" => self.policy.schedules.get(old).is_some_and(|v| v.enabled),
                    _ => self.policy.hooks.get(old).is_some_and(|v| v.enabled),
                };
                if !active {
                    bail!("{at}: select a known enabled definition")
                }
                if let Some(prev) = out.origins.get(&key) {
                    bail!(
                        "{at}: {key} conflicts with {}.{} ({}), choose distinct aliases",
                        prev.source,
                        prev.key,
                        prev.file.display()
                    )
                }
                let mut origin = self.origin(&from);
                // A local field override does not move a primary declaration.
                if has(&self.primary, &from) || checkout && matches!(group, "repos" | "trackers") {
                    origin.file.clone_from(&self.file);
                    origin.layer = "primary";
                } else if legacy_role && skills::ALL_ROLES.contains(&old.as_str()) {
                    // Implicit built-ins exist even without a table in either file.
                    origin.file.clone_from(&self.file);
                    origin.layer = "default";
                }
                out.origins.insert(key.clone(), origin);
                let mut add = |prefix: &str, fields: &[&str]| {
                    for field in fields {
                        let suffix = format!("{prefix}{field}");
                        let path = match group {
                            "repos" if checkout => suffix.clone(),
                            "trackers" if checkout => format!("tickets.{suffix}"),
                            _ => format!("{from}.{suffix}"),
                        };
                        let mut o = self.origin(&path);
                        if legacy_role && suffix == "home" {
                            // Legacy bare roles always use the checkout as their home.
                            o.file.clone_from(&self.file);
                            o.layer = "default";
                        } else if group == "roles"
                            && !director
                            && self.roster.migrated.as_deref() != Some(old.as_str())
                            && o.layer == "default"
                            && matches!(suffix.as_str(), "runner" | "args" | "model" | "home")
                            && (suffix != "home" || self.roster.get(old).unwrap().home.is_some())
                        {
                            o = self.origin(&format!("roles.default.{suffix}"));
                        }
                        if group == "repos"
                            && let Some(root) = out.checkouts.get(name)
                        {
                            o.base.clone_from(root)
                        }
                        out.origins.insert(format!("{key}.{suffix}"), o);
                    }
                };
                match group {
                    "roles" => {
                        add("", KNOWN_ROLE_FIELD_KEYS);
                        add("", &["home", "assignment_only", "instantiable"]);
                        if self.roster.get(old).unwrap().kind == Kind::ProjectLead {
                            add("", KNOWN_DIRECTOR_KEYS);
                            add("fallback.", KNOWN_DIRECTOR_FALLBACK_KEYS);
                        }
                    }
                    "repos" => {
                        add("", &["base_branch", "tracker"]);
                        add("verify.", KNOWN_VERIFY_KEYS);
                        add("commands.", KNOWN_COMMANDS_KEYS);
                        add("forge.", KNOWN_FORGE_KEYS);
                        add("forge.github.", KNOWN_FORGE_GITHUB_KEYS);
                    }
                    "trackers" => {
                        add("", KNOWN_TICKETS_KEYS);
                        add("github.", KNOWN_TICKETS_GITHUB_KEYS);
                        add("linear.", KNOWN_TICKETS_LINEAR_KEYS);
                    }
                    "channels" => add("", &["description", "responder", "enabled"]),
                    "schedules" => add(
                        "",
                        &[
                            "cron", "channel", "message", "timezone", "missed", "enabled",
                        ],
                    ),
                    _ => add("", KNOWN_HOOK_KEYS),
                }
            }
        }
        Ok(())
    }
}
