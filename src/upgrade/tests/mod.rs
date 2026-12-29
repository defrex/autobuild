//! `ab upgrade` unit tests (ADR 030 §1).

mod detect;
mod flows;
#[cfg(unix)]
mod repo_pinned;
mod restart;
#[cfg(unix)]
mod standalone;
mod units;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::detect::HostProbe;
use super::exec::{CommandSpec, Exec, ExecStatus};

/// An in-memory host: every path not listed canonicalizes to itself.
#[derive(Default)]
pub(super) struct FakeProbe {
    /// Symlinks: `path -> resolved`.
    pub canon: HashMap<PathBuf, PathBuf>,
    /// Regular files.
    pub files: HashSet<PathBuf>,
    /// Paths that are not writable (everything else is).
    pub readonly: HashSet<PathBuf>,
    pub contents: HashMap<PathBuf, String>,
    pub executables: HashSet<PathBuf>,
    pub brew: bool,
    pub brew_calls: Cell<u32>,
}

impl FakeProbe {
    pub fn file(mut self, p: &str) -> Self {
        self.files.insert(PathBuf::from(p));
        self
    }

    pub fn link(mut self, from: &str, to: &str) -> Self {
        self.canon.insert(PathBuf::from(from), PathBuf::from(to));
        self.files.insert(PathBuf::from(to));
        self
    }

    pub fn write(mut self, p: &str, body: &str) -> Self {
        self.contents.insert(PathBuf::from(p), body.to_string());
        self
    }

    pub fn readonly(mut self, p: &str) -> Self {
        self.readonly.insert(PathBuf::from(p));
        self
    }

    pub fn exec(mut self, p: &str) -> Self {
        self.executables.insert(PathBuf::from(p));
        self
    }

    pub fn brew(mut self, has: bool) -> Self {
        self.brew = has;
        self
    }
}

impl HostProbe for FakeProbe {
    fn canonicalize(&self, p: &Path) -> Option<PathBuf> {
        Some(
            self.canon
                .get(p)
                .cloned()
                .unwrap_or_else(|| p.to_path_buf()),
        )
    }

    fn is_regular_file(&self, p: &Path) -> bool {
        self.files.contains(p)
    }

    fn is_writable(&self, p: &Path) -> bool {
        !self.readonly.contains(p)
    }

    fn read_to_string(&self, p: &Path) -> Option<String> {
        self.contents.get(p).cloned()
    }

    fn exists(&self, p: &Path) -> bool {
        self.files.contains(p) || self.contents.contains_key(p)
    }

    fn is_executable(&self, p: &Path) -> bool {
        self.executables.contains(p)
    }

    fn brew_has_formula(&self) -> bool {
        self.brew_calls.set(self.brew_calls.get() + 1);
        self.brew
    }
}

/// Records every command; answers from a queue of `(exit code, stdout)` (default: `0`, empty).
#[derive(Default)]
pub(super) struct FakeExec {
    pub calls: RefCell<Vec<CommandSpec>>,
    pub answers: RefCell<Vec<(i32, Vec<u8>)>>,
}

impl FakeExec {
    pub fn answering(answers: Vec<(i32, &str)>) -> Self {
        Self {
            calls: RefCell::default(),
            answers: RefCell::new(
                answers
                    .into_iter()
                    .map(|(c, s)| (c, s.as_bytes().to_vec()))
                    .collect(),
            ),
        }
    }

    pub fn shown(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .map(CommandSpec::display)
            .collect()
    }

    fn next(&self, spec: &CommandSpec) -> (ExecStatus, Vec<u8>) {
        self.calls.borrow_mut().push(spec.clone());
        let mut answers = self.answers.borrow_mut();
        if answers.is_empty() {
            (ExecStatus::code(0), Vec::new())
        } else {
            let (c, out) = answers.remove(0);
            (ExecStatus::code(c), out)
        }
    }
}

impl Exec for FakeExec {
    fn run(&self, spec: &CommandSpec) -> Result<ExecStatus> {
        Ok(self.next(spec).0)
    }

    fn output(&self, spec: &CommandSpec) -> Result<(ExecStatus, Vec<u8>)> {
        Ok(self.next(spec))
    }
}
