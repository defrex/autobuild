use super::*;

// Resolve existing components physically, including symlinks before "..".
// Missing suffixes are allowed. A dangling link is not a missing component.
pub fn destination(path: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            _ => {
                result.push(component);
                match fs::symlink_metadata(&result) {
                    Ok(_) => {
                        result = result.canonicalize()?;
                        if !result.is_dir() {
                            bail!("expected directory")
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(result)
}

#[derive(Clone, PartialEq, Eq, Serialize)]
enum Target {
    State(PathBuf),
    Source(PathBuf, Option<LayoutKind>),
    Checkout(PathBuf),
    Repo(String, Option<String>, Box<ForgeConfig>),
    Tracker(Box<TicketsConfig>),
    Role(Kind, Option<PathBuf>, Option<PathBuf>),
    Route(Option<String>),
    Hook,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Pin {
    owner: String,
    file: PathBuf,
    target: Target,
    routes: Vec<String>,
}

/// Capture when work becomes live. Keep the same pins until handoff, even
/// on subsequent loads. A captured set protects all selected bindings.
#[derive(Default, Clone, Serialize)]
pub struct LiveBindings(Map<Pin>);

impl LiveBindings {
    pub(super) fn state(&mut self, path: &Path, state: &Path) -> Result<()> {
        self.0.insert(
            "state_dir".into(),
            Pin {
                owner: "profile".into(),
                file: checked_file(path)?,
                target: Target::State(state.into()),
                routes: vec![],
            },
        );
        Ok(())
    }
    pub(super) fn source(&mut self, src: &Source) -> Result<()> {
        let layout = src.sel.checkout.as_ref().map(|_| src.layout.kind());
        self.0.insert(
            format!("sources.{}", src.id),
            Pin {
                owner: src.id.clone(),
                file: checked_file(&src.file)?,
                target: Target::Source(src.layout.repo_root().canonicalize()?, layout),
                routes: vec![],
            },
        );
        Ok(())
    }

    fn check(&self, next: &Self, live: bool) -> Result<()> {
        for (key, old) in &self.0 {
            let new = next.0.get(key);
            let changed = if live {
                new != Some(old)
            } else {
                match &old.target {
                    Target::State(_) | Target::Source(..) => new != Some(old),
                    Target::Role(_, home, _) => match new {
                        Some(Pin {
                            owner,
                            target: Target::Role(_, other, _),
                            ..
                        }) => home != other || owner != &old.owner,
                        _ => false,
                    },
                    _ => false,
                }
            };
            if changed {
                let to = new.map_or_else(
                    || "removed".into(),
                    |p| format!("{} ({})", p.owner, p.file.display()),
                );
                bail!(
                    "{key}: changed binding from {} ({}) to {to}, reconcile before reloading",
                    old.owner,
                    old.file.display()
                )
            }
        }
        Ok(())
    }
}

pub(super) fn capture(out: &ResolvedProfile) -> Result<LiveBindings> {
    let mut pins = out.pins.clone();
    let mut pin = |key: String, target: Target| -> Result<()> {
        let origin = &out.origins[&key];
        let routes = out.routing.get(&key).cloned().unwrap_or_default();
        pins.0.insert(
            key,
            Pin {
                owner: format!("{}.{}", origin.source, origin.key),
                file: checked_file(&origin.file)?,
                target,
                routes,
            },
        );
        Ok(())
    };
    for (name, path) in &out.checkouts {
        pin(format!("checkouts.{name}"), Target::Checkout(path.clone()))?;
    }
    for (name, r) in &out.repos {
        pin(
            format!("repos.{name}"),
            Target::Repo(
                r.base_branch.clone(),
                r.tracker.clone(),
                Box::new(r.forge.clone()),
            ),
        )?;
    }
    for (name, t) in &out.trackers {
        pin(
            format!("trackers.{name}"),
            Target::Tracker(Box::new(t.clone())),
        )?;
    }
    for (name, r) in out.roster.iter() {
        pin(
            format!("roles.{name}"),
            Target::Role(r.kind, r.home.clone(), out.skills.get(name).cloned()),
        )?;
    }
    for (name, c) in &out.channels {
        pin(
            format!("channels.{name}"),
            Target::Route(c.responder.clone()),
        )?;
    }
    for (name, s) in &out.schedules {
        pin(
            format!("schedules.{name}"),
            Target::Route(s.channel.clone()),
        )?;
    }
    for name in out.hooks.keys() {
        pin(format!("hooks.{name}"), Target::Hook)?;
    }
    Ok(pins)
}

pub struct ProfileSnapshot {
    path: PathBuf,
    current: ResolvedProfile,
}

impl ProfileSnapshot {
    pub fn load(path: &Path, runtime: &ScopedOverrides, live: &LiveBindings) -> Result<Self> {
        let path = std::path::absolute(path)?;
        let current = resolve_profile(&path, runtime)?;
        live.check(&current.pins, true)?;
        Ok(Self { path, current })
    }
    pub(crate) fn live(path: &Path, bindings: &LiveBindings) -> Result<Self> {
        let current = resolve_inner(path, &Default::default(), true)?;
        bindings.check(&current.pins, true)?;
        Ok(Self {
            path: path.into(),
            current,
        })
    }
    pub fn current(&self) -> &ResolvedProfile {
        &self.current
    }
    pub fn reload(&mut self, runtime: &ScopedOverrides, live: &LiveBindings) -> Result<()> {
        *self = self.stage_reload(runtime, live)?;
        Ok(())
    }
    pub(crate) fn stage_reload(
        &self,
        runtime: &ScopedOverrides,
        live: &LiveBindings,
    ) -> Result<Self> {
        let candidate = Self::load(&self.path, runtime, live)?;
        self.current.pins.check(&candidate.current.pins, false)?;
        Ok(candidate)
    }
}

impl LiveBindings {
    /// Prior profile Boards hashed canonical homes. Conversion is only safe
    /// under the admission locks while every old home still resolves.
    pub(crate) fn canonical_homes(mut self) -> Result<Self> {
        for pin in self.0.values_mut() {
            if let Target::Role(_, Some(home), _) = &mut pin.target {
                *home = home.canonicalize()?;
            }
        }
        Ok(self)
    }
    pub(crate) fn watch_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for pin in self.0.values() {
            paths.push(pin.file.clone());
            if let Target::Source(root, _) = &pin.target {
                paths.push(root.join(".autobuild/local.toml"));
                paths.push(root.join("autobuild.toml"));
                paths.push(root.join(".autobuild/autobuild.toml"));
            }
        }
        paths.sort();
        paths.dedup();
        paths
    }
}
