//! Import planning and execution: relation resolution, cycle checks, topological order,
//! `id-map.json` resume and the create/block loop.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use super::{ImportInput, append_section};

/// Default id-map file name, written next to the imported bundle.
pub const ID_MAP_FILE: &str = "id-map.json";
const ID_MAP_VERSION: u32 = 1;

/// `id-map.json`: old → new ids of an import, plus deferred blocker edges already applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdMap {
    pub version: u32,
    pub origin: String,
    pub target_source: String,
    #[serde(default)]
    pub entries: BTreeMap<String, String>,
    /// Deferred `(dependent_old, blocker_old)` edges already attached on the target.
    #[serde(default)]
    pub applied_blocks: BTreeSet<(String, String)>,
}

impl IdMap {
    pub fn new(origin: &str, target_source: &str) -> Self {
        Self {
            version: ID_MAP_VERSION,
            origin: origin.to_string(),
            target_source: target_source.to_string(),
            entries: BTreeMap::new(),
            applied_blocks: BTreeSet::new(),
        }
    }

    /// Loads `path`, or starts an empty map when it does not exist. A map written for a different
    /// origin or target source is refused.
    pub fn load(path: &Path, origin: &str, target_source: &str) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::new(origin, target_source));
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let value: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("invalid id-map {}: {e}", path.display()))?;
        match value.get("version").and_then(|v| v.as_u64()) {
            Some(v) if v == u64::from(ID_MAP_VERSION) => {}
            other => bail!(
                "unsupported id-map version {} in {} (this Autobuild reads version {ID_MAP_VERSION})",
                other.map_or("missing".to_string(), |v| v.to_string()),
                path.display()
            ),
        }
        let map: IdMap = serde_json::from_value(value)
            .map_err(|e| anyhow!("invalid id-map {}: {e}", path.display()))?;
        if map.origin != origin || map.target_source != target_source {
            bail!(
                "id-map {} was written for {}→{}; pass --map-file for a different import",
                path.display(),
                map.origin,
                map.target_source
            );
        }
        Ok(map)
    }

    /// Writes the map atomically (temp file in the same directory + rename).
    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| ID_MAP_FILE.to_string());
        let tmp = path.with_file_name(format!(
            "{name}.tmp-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let text = serde_json::to_string_pretty(self)? + "\n";
        let result = (|| -> std::io::Result<()> {
            fs::write(&tmp, &text)?;
            fs::File::open(&tmp)?.sync_all()?;
            fs::rename(&tmp, path)
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("cannot write {}", path.display()));
        }
        Ok(())
    }
}

/// What an import step does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepAction {
    Create,
    /// Already imported (id-map entry) as this new id.
    Skip(String),
}

/// One ticket of an [`ImportPlan`], in creation order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub old_id: String,
    pub title: String,
    pub action: StepAction,
    pub status: String,
    pub kind: String,
    pub priority: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    /// Sent only when it differs from the bundle's `base_branch`.
    pub target_branch: Option<String>,
    /// In-plan parent (old id); created or skipped earlier in the plan.
    pub parent_old: Option<String>,
    /// In-plan, non-deferred blockers (old ids); created or skipped earlier in the plan.
    pub blocked_by_old: Vec<String>,
    /// Parent outside the selection resolved through the id-map (new id).
    pub parent_mapped: Option<String>,
    /// Blockers outside the selection resolved through the id-map (new ids).
    pub blocked_by_mapped: Vec<String>,
    /// Body with the origin footer appended.
    pub body: String,
    /// How a 1.x status was derived, for display.
    pub from: Option<String>,
}

/// A blocker edge attached after both tickets exist (breaks a parent/blocker mixed cycle).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredBlock {
    pub dependent: String,
    pub blocker: String,
    /// Already in the id-map's `applied_blocks`.
    pub applied: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportPlan {
    pub steps: Vec<PlanStep>,
    pub deferred_blocks: Vec<DeferredBlock>,
    pub warnings: Vec<String>,
    /// Cycles or other plan errors; when non-empty nothing may be written.
    pub errors: Vec<String>,
}

impl ImportPlan {
    pub fn would_create(&self) -> usize {
        self.steps
            .iter()
            .filter(|s| s.action == StepAction::Create)
            .count()
    }

    pub fn skipped(&self) -> usize {
        self.steps.len() - self.would_create()
    }

    pub fn pending_blocks(&self) -> usize {
        self.deferred_blocks.iter().filter(|d| !d.applied).count()
    }
}

/// Plans an import of `input` (tickets.md §7.1).
///
/// - **Selection:** `status_filter` applies to the mapped 2.0 statuses; the selected set is the
///   only universe for relations (a filtered-out ticket counts as not in the bundle).
/// - **Relations:** a parent or blocker in the selection is an in-plan edge; otherwise an id-map
///   entry remaps it; otherwise it is warned, dropped and recorded in the footer. Self-blockers
///   and in-plan parents that are not `node` tickets are treated the same way.
/// - **Ordering**, over every selected ticket (already-imported ones included): pure parent and
///   pure blocker cycles are errors; Kahn's algorithm with input-order ties orders parents and
///   blockers first; a mixed cycle is broken by emitting the earliest remaining ticket whose
///   parent is already emitted and deferring its still-pending blocker edges.
/// - **Resume:** steps whose old id is in the id-map become [`StepAction::Skip`]; deferred edges
///   stay in the plan and are marked applied when listed in `applied_blocks`.
pub fn plan_import(
    input: &ImportInput,
    status_filter: Option<&[String]>,
    map: &IdMap,
) -> ImportPlan {
    let mut plan = ImportPlan::default();
    let selected: Vec<&super::SourceTicket> = input
        .tickets
        .iter()
        .filter(|t| status_filter.is_none_or(|f| f.contains(&t.status)))
        .collect();
    let n = selected.len();
    let index: HashMap<&str, usize> = selected
        .iter()
        .enumerate()
        .map(|(i, t)| (t.old_id.as_str(), i))
        .collect();

    // Step B: relation resolution.
    let mut parent_of: Vec<Option<usize>> = vec![None; n];
    let mut parent_mapped: Vec<Option<String>> = vec![None; n];
    let mut blockers_of: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut blockers_mapped: Vec<Vec<String>> = vec![Vec::new(); n];
    let mut notes: Vec<Vec<String>> = vec![Vec::new(); n];
    for (i, t) in selected.iter().enumerate() {
        if let Some(p) = t.parent.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            match index.get(p) {
                Some(&pi) if pi == i => {
                    plan.warnings.push(format!(
                        "{}: parent {p} is the ticket itself; recorded in the body",
                        t.old_id
                    ));
                    notes[i].push(format!("Unmapped parent: {p}"));
                }
                Some(&pi) if selected[pi].kind != "node" => {
                    plan.warnings.push(format!(
                        "{}: parent {p} is not a node ticket; recorded in the body",
                        t.old_id
                    ));
                    notes[i].push(format!("Unmapped parent: {p}"));
                }
                Some(&pi) => parent_of[i] = Some(pi),
                None => match map.entries.get(p) {
                    Some(new) => parent_mapped[i] = Some(new.clone()),
                    None => {
                        plan.warnings.push(format!(
                            "{}: parent {p} is not in this import; recorded in the body",
                            t.old_id
                        ));
                        notes[i].push(format!("Unmapped parent: {p}"));
                    }
                },
            }
        }
        let mut unmapped = Vec::new();
        let mut seen = HashSet::new();
        for b in t
            .blocked_by
            .iter()
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
        {
            if !seen.insert(b) {
                continue;
            }
            match index.get(b) {
                Some(&bi) if bi == i => {
                    plan.warnings
                        .push(format!("{}: blocks itself; recorded in the body", t.old_id));
                    unmapped.push(b.to_string());
                }
                Some(&bi) => blockers_of[i].push(bi),
                None => match map.entries.get(b) {
                    Some(new) => {
                        if !blockers_mapped[i].contains(new) {
                            blockers_mapped[i].push(new.clone());
                        }
                    }
                    None => {
                        plan.warnings.push(format!(
                            "{}: blocker {b} is not in this import; recorded in the body",
                            t.old_id
                        ));
                        unmapped.push(b.to_string());
                    }
                },
            }
        }
        if !unmapped.is_empty() {
            notes[i].push(format!("Unmapped blockers: {}", unmapped.join(", ")));
        }
    }

    // Step C.1 / C.2: pure cycles.
    let id = |i: usize| selected[i].old_id.as_str();
    let parent_adj: Vec<Vec<usize>> = parent_of
        .iter()
        .map(|p| p.iter().copied().collect())
        .collect();
    for cycle in find_cycles(&parent_adj) {
        plan.errors.push(format!(
            "integration tree cycle: {}",
            render_cycle(&cycle, &id)
        ));
    }
    for cycle in find_cycles(&blockers_of) {
        plan.errors
            .push(format!("blocker cycle: {}", render_cycle(&cycle, &id)));
    }
    if !plan.errors.is_empty() {
        return plan;
    }

    // Step C.3: combined Kahn with input-order ties and the mixed-cycle tie-break.
    let mut indeg = vec![0usize; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    for i in 0..n {
        if let Some(p) = parent_of[i] {
            indeg[i] += 1;
            dependents[p].push(i);
        }
        for &b in &blockers_of[i] {
            indeg[i] += 1;
            dependents[b].push(i);
        }
    }
    let mut remaining: BTreeSet<usize> = (0..n).collect();
    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    let mut deferred: HashSet<(usize, usize)> = HashSet::new();
    let mut deferred_order: Vec<(usize, usize)> = Vec::new();
    let mut order = Vec::with_capacity(n);
    while !remaining.is_empty() {
        let v = match ready.pop_first() {
            Some(v) => v,
            None => {
                // Mixed cycle: the parent graph is acyclic, so some remaining ticket's parent is
                // already emitted (or absent).
                let v = *remaining
                    .iter()
                    .find(|&&v| parent_of[v].is_none_or(|p| !remaining.contains(&p)))
                    .expect("parent graph is acyclic");
                for &b in &blockers_of[v] {
                    if remaining.contains(&b) && deferred.insert((v, b)) {
                        deferred_order.push((v, b));
                        indeg[v] -= 1;
                    }
                }
                debug_assert_eq!(indeg[v], 0);
                v
            }
        };
        remaining.remove(&v);
        order.push(v);
        for &d in &dependents[v] {
            // A deferred edge's dependent was emitted when it was deferred, so it is skipped
            // here by the `remaining` check.
            if remaining.contains(&d) {
                indeg[d] -= 1;
                if indeg[d] == 0 {
                    ready.insert(d);
                }
            }
        }
    }

    // Step D: steps, id-map skips and footers.
    let base_branch = input.base_branch.as_deref();
    let mut in_progress = 0;
    for &i in &order {
        let t = selected[i];
        let action = match map.entries.get(&t.old_id) {
            Some(new) => StepAction::Skip(new.clone()),
            None => StepAction::Create,
        };
        if action == StepAction::Create && t.status == "in_progress" {
            in_progress += 1;
        }
        let target_branch = t
            .target_branch
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty() && Some(*b) != base_branch)
            .map(ToString::to_string);
        let mut body = t.body.clone();
        let mut footer = format!("---\nImported from {}:{}", input.origin, t.old_id);
        if let Some(url) = t.external_url.as_deref().filter(|u| !u.trim().is_empty()) {
            footer.push_str(&format!(" ({url})"));
        }
        footer.push('\n');
        for note in notes[i].iter().chain(&t.notes) {
            footer.push_str(note);
            footer.push('\n');
        }
        append_section(&mut body, &footer);
        plan.steps.push(PlanStep {
            old_id: t.old_id.clone(),
            title: t.title.clone(),
            action,
            status: t.status.clone(),
            kind: t.kind.clone(),
            priority: t.priority.clone(),
            labels: t.labels.clone(),
            assignees: t.assignees.clone(),
            target_branch,
            parent_old: parent_of[i].map(|p| selected[p].old_id.clone()),
            blocked_by_old: blockers_of[i]
                .iter()
                .filter(|&&b| !deferred.contains(&(i, b)))
                .map(|&b| selected[b].old_id.clone())
                .collect(),
            parent_mapped: parent_mapped[i].clone(),
            blocked_by_mapped: blockers_mapped[i].clone(),
            body,
            from: t.from.clone(),
        });
    }
    for (dep, by) in deferred_order {
        let key = (selected[dep].old_id.clone(), selected[by].old_id.clone());
        plan.deferred_blocks.push(DeferredBlock {
            applied: map.applied_blocks.contains(&key),
            dependent: key.0,
            blocker: key.1,
        });
    }
    if in_progress > 0 {
        plan.warnings.push(format!(
            "{in_progress} tickets imported as in_progress have no 2.0 build; move them to ready to dispatch"
        ));
    }
    plan
}

/// One cycle per non-trivial strongly connected component of `adj` (edges `v → adj[v][..]`),
/// starting at the component's earliest vertex.
fn find_cycles(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let mut cycles = Vec::new();
    for comp in strongly_connected(adj) {
        if comp.len() < 2 {
            continue;
        }
        let members: HashSet<usize> = comp.iter().copied().collect();
        let start = *comp.iter().min().expect("non-empty component");
        // BFS from `start` back to `start` inside the component.
        let mut prev: HashMap<usize, usize> = HashMap::new();
        let mut queue = VecDeque::from([start]);
        let mut last = None;
        'bfs: while let Some(v) = queue.pop_front() {
            let mut next: Vec<usize> = adj[v]
                .iter()
                .copied()
                .filter(|w| members.contains(w))
                .collect();
            next.sort_unstable();
            for w in next {
                if w == start {
                    last = Some(v);
                    break 'bfs;
                }
                if let std::collections::hash_map::Entry::Vacant(e) = prev.entry(w) {
                    e.insert(v);
                    queue.push_back(w);
                }
            }
        }
        let mut path = Vec::new();
        let mut cur = last.expect("strongly connected component has a cycle");
        while cur != start {
            path.push(cur);
            cur = prev[&cur];
        }
        path.push(start);
        path.reverse();
        cycles.push(path);
    }
    cycles.sort();
    cycles
}

/// Tarjan's algorithm, iterative.
fn strongly_connected(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = adj.len();
    let unvisited = usize::MAX;
    let mut index = vec![unvisited; n];
    let mut low = vec![0; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut next = 0;
    let mut out = Vec::new();
    for root in 0..n {
        if index[root] != unvisited {
            continue;
        }
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        let mut call: Vec<(usize, usize)> = vec![(root, 0)];
        while let Some(top) = call.len().checked_sub(1) {
            let (v, ei) = call[top];
            if ei < adj[v].len() {
                call[top].1 += 1;
                let w = adj[v][ei];
                if index[w] == unvisited {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    call.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
            } else {
                call.pop();
                if let Some(&(u, _)) = call.last() {
                    low[u] = low[u].min(low[v]);
                }
                if low[v] == index[v] {
                    let mut comp = Vec::new();
                    loop {
                        let w = stack.pop().expect("tarjan stack");
                        on_stack[w] = false;
                        comp.push(w);
                        if w == v {
                            break;
                        }
                    }
                    out.push(comp);
                }
            }
        }
    }
    out
}

fn render_cycle<'a>(cycle: &[usize], id: &impl Fn(usize) -> &'a str) -> String {
    let mut parts: Vec<&str> = cycle.iter().map(|&i| id(i)).collect();
    parts.push(id(cycle[0]));
    parts.join(" → ")
}

/// One create request, with parent and blockers already remapped to new ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportCreate {
    pub title: String,
    pub body: String,
    pub status: String,
    pub target_branch: Option<String>,
    pub labels: Vec<String>,
    /// `None` for `normal`, so adapters without the `priority` capability accept plain tickets.
    pub priority: Option<String>,
    pub assignees: Vec<String>,
    /// `None` for `work`, so adapters without `integration_tree` accept plain tickets.
    pub kind: Option<String>,
    pub parent_id: Option<String>,
    pub blocked_by: Vec<String>,
}

/// Where an import writes: the service's ticket API in production, a fake in unit tests.
pub trait TicketSink {
    /// Creates a ticket and returns its new canonical id.
    fn create(&mut self, req: &ImportCreate) -> Result<String>;
    /// Adds `blocker_id` to `id`'s blockers (an existing edge must be a no-op).
    fn block(&mut self, id: &str, blocker_id: &str) -> Result<()>;
}

/// What [`execute_plan`] did (or, in dry-run, would do).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutcome {
    /// Old → new for every created or skipped step.
    pub new_ids: BTreeMap<String, String>,
    pub created: usize,
    pub skipped: usize,
    /// Deferred `(dependent_old, blocker_old)` edges applied by this run.
    pub applied_blocks: Vec<(String, String)>,
}

/// Executes `plan`: creates tickets in order, saving `map` to `map_path` after each create, then
/// attaches pending deferred blocker edges (each recorded in `applied_blocks` and saved).
///
/// Dry-run makes no sink calls and writes no map. Otherwise, when anything is pending, the map is
/// first written up front so an unwritable location fails before any ticket exists. A failure
/// part-way returns an error naming the ticket and the resume hint.
pub fn execute_plan(
    plan: &ImportPlan,
    sink: &mut dyn TicketSink,
    map: &mut IdMap,
    map_path: &Path,
    dry_run: bool,
) -> Result<ExecOutcome> {
    if !plan.errors.is_empty() {
        bail!("import plan has errors: {}", plan.errors.join("; "));
    }
    let mut out = ExecOutcome::default();
    let total = plan.would_create();
    if dry_run {
        for step in &plan.steps {
            if let StepAction::Skip(new) = &step.action {
                out.new_ids.insert(step.old_id.clone(), new.clone());
                out.skipped += 1;
            }
        }
        return Ok(out);
    }
    if total > 0 || plan.pending_blocks() > 0 {
        map.save_atomic(map_path).map_err(|e| {
            anyhow!(
                "cannot write id map {}: {e:#} (pass --map-file <path> to write it elsewhere)",
                map_path.display()
            )
        })?;
    }
    let resume_hint = |created: usize| {
        format!("imported {created} of {total}; re-run the same command to resume")
    };
    for step in &plan.steps {
        match &step.action {
            StepAction::Skip(new) => {
                out.new_ids.insert(step.old_id.clone(), new.clone());
                out.skipped += 1;
            }
            StepAction::Create => {
                let remap = |old: &str| -> Result<String> {
                    map.entries
                        .get(old)
                        .cloned()
                        .ok_or_else(|| anyhow!("{old} has no new id yet (plan order bug)"))
                };
                let parent_id = match (&step.parent_old, &step.parent_mapped) {
                    (Some(old), _) => Some(remap(old)?),
                    (None, mapped) => mapped.clone(),
                };
                let mut blocked_by: Vec<String> = Vec::new();
                for old in &step.blocked_by_old {
                    let new = remap(old)?;
                    if !blocked_by.contains(&new) {
                        blocked_by.push(new);
                    }
                }
                for new in &step.blocked_by_mapped {
                    if !blocked_by.contains(new) {
                        blocked_by.push(new.clone());
                    }
                }
                let req = ImportCreate {
                    title: step.title.clone(),
                    body: step.body.clone(),
                    status: step.status.clone(),
                    target_branch: step.target_branch.clone(),
                    labels: step.labels.clone(),
                    priority: (step.priority != "normal").then(|| step.priority.clone()),
                    assignees: step.assignees.clone(),
                    kind: (step.kind != "work").then(|| step.kind.clone()),
                    parent_id,
                    blocked_by,
                };
                let new = sink.create(&req).map_err(|e| {
                    anyhow!(
                        "importing {} \"{}\": {e:#}\n{}",
                        step.old_id,
                        step.title,
                        resume_hint(out.created)
                    )
                })?;
                map.entries.insert(step.old_id.clone(), new.clone());
                out.created += 1;
                map.save_atomic(map_path).map_err(|e| {
                    anyhow!(
                        "created {} as {new} but could not record it: {e:#}\n{} (delete {new} first or add it to the id map by hand)",
                        step.old_id,
                        resume_hint(out.created)
                    )
                })?;
                out.new_ids.insert(step.old_id.clone(), new);
            }
        }
    }
    for d in plan.deferred_blocks.iter().filter(|d| !d.applied) {
        let key = (d.dependent.clone(), d.blocker.clone());
        if map.applied_blocks.contains(&key) {
            continue;
        }
        let lookup = |old: &str| {
            map.entries
                .get(old)
                .cloned()
                .ok_or_else(|| anyhow!("{old} has no new id (plan order bug)"))
        };
        let (dep_new, by_new) = (lookup(&d.dependent)?, lookup(&d.blocker)?);
        sink.block(&dep_new, &by_new).map_err(|e| {
            anyhow!(
                "attaching blocker {} to {}: {e:#}\n{}",
                d.blocker,
                d.dependent,
                resume_hint(out.created)
            )
        })?;
        map.applied_blocks.insert(key.clone());
        map.save_atomic(map_path)
            .with_context(|| format!("recording blocker {} on {}", d.blocker, d.dependent))?;
        out.applied_blocks.push(key);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tickets::portable::{Layout, SourceTicket};

    fn t(id: &str) -> SourceTicket {
        SourceTicket {
            old_id: id.to_string(),
            title: format!("Title {id}"),
            body: format!("Body {id}\n"),
            status: "ready".to_string(),
            priority: "normal".to_string(),
            labels: vec![],
            assignees: vec![],
            kind: "work".to_string(),
            parent: None,
            blocked_by: vec![],
            target_branch: None,
            external_url: None,
            notes: vec![],
            from: None,
        }
    }

    fn node(id: &str) -> SourceTicket {
        SourceTicket {
            kind: "node".to_string(),
            ..t(id)
        }
    }

    fn input(tickets: Vec<SourceTicket>) -> ImportInput {
        ImportInput {
            layout: Layout::Bundle2,
            origin: "local".to_string(),
            base_branch: Some("main".to_string()),
            tickets,
            warnings: vec![],
            errors: vec![],
        }
    }

    fn empty_map() -> IdMap {
        IdMap::new("local", "command")
    }

    fn order(plan: &ImportPlan) -> Vec<&str> {
        plan.steps.iter().map(|s| s.old_id.as_str()).collect()
    }

    fn deferred(plan: &ImportPlan) -> Vec<(&str, &str, bool)> {
        plan.deferred_blocks
            .iter()
            .map(|d| (d.dependent.as_str(), d.blocker.as_str(), d.applied))
            .collect()
    }

    #[test]
    fn parents_and_blockers_come_first() {
        let mut child = t("A");
        child.parent = Some("N".to_string());
        child.blocked_by = vec!["B".to_string(), "B".to_string()];
        let b = t("B");
        let n = node("N");
        let plan = plan_import(&input(vec![child, b, n]), None, &empty_map());
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(order(&plan), vec!["B", "N", "A"]);
        let a = &plan.steps[2];
        assert_eq!(a.parent_old.as_deref(), Some("N"));
        assert_eq!(a.blocked_by_old, vec!["B".to_string()]);
        assert!(plan.deferred_blocks.is_empty());
    }

    #[test]
    fn pure_cycles_are_errors() {
        let mut a = node("a");
        a.parent = Some("b".to_string());
        let mut b = node("b");
        b.parent = Some("a".to_string());
        let plan = plan_import(&input(vec![a, b]), None, &empty_map());
        assert_eq!(
            plan.errors,
            vec!["integration tree cycle: a → b → a".to_string()]
        );
        assert!(plan.steps.is_empty());

        let mut a = t("a");
        a.blocked_by = vec!["c".to_string()];
        let mut b = t("b");
        b.blocked_by = vec!["a".to_string()];
        let mut c = t("c");
        c.blocked_by = vec!["b".to_string()];
        let plan = plan_import(&input(vec![a, b, c]), None, &empty_map());
        assert_eq!(
            plan.errors,
            vec!["blocker cycle: a → c → b → a".to_string()]
        );
    }

    fn mixed() -> Vec<SourceTicket> {
        // Node N is blocked by its own child C.
        let mut n = node("N");
        n.blocked_by = vec!["C".to_string()];
        let mut c = t("C");
        c.parent = Some("N".to_string());
        vec![c, n]
    }

    #[test]
    fn mixed_cycle_defers_the_blocker_edge() {
        let plan = plan_import(&input(mixed()), None, &empty_map());
        assert!(plan.errors.is_empty(), "{:?}", plan.errors);
        assert_eq!(order(&plan), vec!["N", "C"]);
        assert_eq!(deferred(&plan), vec![("N", "C", false)]);
        assert!(plan.steps[0].blocked_by_old.is_empty());
        assert_eq!(plan.steps[1].parent_old.as_deref(), Some("N"));
    }

    #[test]
    fn mixed_cycle_with_node_already_imported_still_defers() {
        let mut map = empty_map();
        map.entries.insert("N".to_string(), "#1".to_string());
        let plan = plan_import(&input(mixed()), None, &map);
        assert_eq!(order(&plan), vec!["N", "C"]);
        assert_eq!(plan.steps[0].action, StepAction::Skip("#1".to_string()));
        assert_eq!(plan.steps[1].action, StepAction::Create);
        assert_eq!(deferred(&plan), vec![("N", "C", false)]);
        assert_eq!(plan.would_create(), 1);
    }

    #[test]
    fn mixed_cycle_both_mapped_edge_pending_or_applied() {
        let mut map = empty_map();
        map.entries.insert("N".to_string(), "#1".to_string());
        map.entries.insert("C".to_string(), "#2".to_string());
        let plan = plan_import(&input(mixed()), None, &map);
        assert_eq!(plan.would_create(), 0);
        assert_eq!(plan.pending_blocks(), 1);

        map.applied_blocks
            .insert(("N".to_string(), "C".to_string()));
        let plan = plan_import(&input(mixed()), None, &map);
        assert_eq!(deferred(&plan), vec![("N", "C", true)]);
        assert_eq!(plan.pending_blocks(), 0);
    }

    #[test]
    fn unmapped_relations_warn_and_land_in_the_footer() {
        let mut a = t("A");
        a.parent = Some("X".to_string());
        a.blocked_by = vec!["Y".to_string(), "A".to_string(), "Z".to_string()];
        a.external_url = Some("https://example.test/1".to_string());
        a.notes = vec!["1.x issue links: closes #1".to_string()];
        let mut map = empty_map();
        map.entries.insert("Z".to_string(), "#9".to_string());
        let plan = plan_import(&input(vec![a]), None, &map);
        let s = &plan.steps[0];
        assert_eq!(s.parent_old, None);
        assert_eq!(s.blocked_by_mapped, vec!["#9".to_string()]);
        assert_eq!(
            s.body,
            "Body A\n\n---\nImported from local:A (https://example.test/1)\nUnmapped parent: X\nUnmapped blockers: Y, A\n1.x issue links: closes #1\n"
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w == "A: parent X is not in this import; recorded in the body")
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w == "A: blocker Y is not in this import; recorded in the body")
        );
        assert!(plan.warnings.iter().any(|w| w.contains("blocks itself")));
    }

    #[test]
    fn non_node_parent_is_dropped() {
        let mut a = t("A");
        a.parent = Some("B".to_string());
        let plan = plan_import(&input(vec![a, t("B")]), None, &empty_map());
        let a = plan.steps.iter().find(|s| s.old_id == "A").unwrap();
        assert_eq!(a.parent_old, None);
        assert!(a.body.contains("Unmapped parent: B"));
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.contains("not a node ticket"))
        );
    }

    #[test]
    fn footer_is_always_present_even_for_empty_body() {
        let mut a = t("A");
        a.body = String::new();
        let plan = plan_import(&input(vec![a]), None, &empty_map());
        assert_eq!(plan.steps[0].body, "---\nImported from local:A\n");
    }

    #[test]
    fn status_filter_cuts_relations_unless_mapped() {
        let mut a = t("A");
        a.blocked_by = vec!["B".to_string()];
        let mut b = t("B");
        b.status = "done".to_string();
        let filter = vec!["ready".to_string()];
        let plan = plan_import(
            &input(vec![a.clone(), b.clone()]),
            Some(&filter),
            &empty_map(),
        );
        assert_eq!(order(&plan), vec!["A"]);
        assert!(plan.steps[0].blocked_by_old.is_empty());
        assert!(plan.steps[0].body.contains("Unmapped blockers: B"));

        let mut map = empty_map();
        map.entries.insert("B".to_string(), "#5".to_string());
        let plan = plan_import(&input(vec![a, b]), Some(&filter), &map);
        assert_eq!(plan.steps[0].blocked_by_mapped, vec!["#5".to_string()]);
        assert!(!plan.steps[0].body.contains("Unmapped"));
    }

    #[test]
    fn target_branch_only_when_not_base_and_in_progress_warning() {
        let mut a = t("A");
        a.target_branch = Some("main".to_string());
        let mut b = t("B");
        b.target_branch = Some("release".to_string());
        b.status = "in_progress".to_string();
        let plan = plan_import(&input(vec![a, b]), None, &empty_map());
        assert_eq!(plan.steps[0].target_branch, None);
        assert_eq!(plan.steps[1].target_branch.as_deref(), Some("release"));
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.starts_with("1 tickets imported as in_progress"))
        );
    }

    #[derive(Default)]
    struct FakeSink {
        next: usize,
        fail_create_at: Option<usize>,
        fail_block: bool,
        creates: Vec<ImportCreate>,
        blocks: Vec<(String, String)>,
    }

    impl TicketSink for FakeSink {
        fn create(&mut self, req: &ImportCreate) -> Result<String> {
            if self.fail_create_at == Some(self.creates.len()) {
                bail!("boom");
            }
            self.next += 1;
            self.creates.push(req.clone());
            Ok(format!("#{}", self.next))
        }
        fn block(&mut self, id: &str, by: &str) -> Result<()> {
            if self.fail_block {
                bail!("nope");
            }
            self.blocks.push((id.to_string(), by.to_string()));
            Ok(())
        }
    }

    #[test]
    fn execute_remaps_and_resumes_after_create_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join(ID_MAP_FILE);
        let mut n = node("N");
        n.priority = "high".to_string();
        let mut a = t("A");
        a.parent = Some("N".to_string());
        let mut b = t("B");
        b.blocked_by = vec!["A".to_string()];
        let tickets = vec![n, a, b, t("D")];

        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(tickets.clone()), None, &map);
        let mut sink = FakeSink {
            fail_create_at: Some(2),
            ..FakeSink::default()
        };
        let err = execute_plan(&plan, &mut sink, &mut map, &map_path, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("re-run the same command to resume"), "{err}");
        assert!(err.contains("imported 2 of 4"), "{err}");
        assert_eq!(sink.creates.len(), 2);
        assert_eq!(sink.creates[0].kind.as_deref(), Some("node"));
        assert_eq!(sink.creates[0].priority.as_deref(), Some("high"));
        assert_eq!(sink.creates[1].parent_id.as_deref(), Some("#1"));
        assert_eq!(sink.creates[1].kind, None);
        assert_eq!(sink.creates[1].priority, None);

        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        assert_eq!(map.entries.len(), 2);
        let plan = plan_import(&input(tickets), None, &map);
        assert_eq!(plan.would_create(), 2);
        let mut sink2 = FakeSink {
            next: 10,
            ..FakeSink::default()
        };
        let out = execute_plan(&plan, &mut sink2, &mut map, &map_path, false).unwrap();
        assert_eq!((out.created, out.skipped), (2, 2));
        let b_req = sink2.creates.iter().find(|c| c.title == "Title B").unwrap();
        assert_eq!(b_req.blocked_by, vec!["#2".to_string()]);
        let saved = IdMap::load(&map_path, "local", "command").unwrap();
        assert_eq!(saved.entries.len(), 4);
    }

    #[test]
    fn execute_resumes_deferred_blocks_once() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join(ID_MAP_FILE);
        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(mixed()), None, &map);
        let mut sink = FakeSink {
            fail_block: true,
            ..FakeSink::default()
        };
        let err = execute_plan(&plan, &mut sink, &mut map, &map_path, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("attaching blocker C to N"), "{err}");
        assert!(err.contains("re-run the same command to resume"), "{err}");

        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(mixed()), None, &map);
        assert_eq!((plan.would_create(), plan.pending_blocks()), (0, 1));
        let mut sink = FakeSink::default();
        let out = execute_plan(&plan, &mut sink, &mut map, &map_path, false).unwrap();
        assert!(sink.creates.is_empty());
        assert_eq!(sink.blocks, vec![("#1".to_string(), "#2".to_string())]);
        assert_eq!(out.applied_blocks.len(), 1);

        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(mixed()), None, &map);
        assert_eq!(plan.pending_blocks(), 0);
        let mut sink = FakeSink::default();
        execute_plan(&plan, &mut sink, &mut map, &map_path, false).unwrap();
        assert!(sink.blocks.is_empty() && sink.creates.is_empty());
    }

    #[test]
    fn dry_run_and_noop_runs_write_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join(ID_MAP_FILE);
        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(mixed()), None, &map);
        let mut sink = FakeSink::default();
        let out = execute_plan(&plan, &mut sink, &mut map, &map_path, true).unwrap();
        assert_eq!(out.created, 0);
        assert!(sink.creates.is_empty() && sink.blocks.is_empty());
        assert!(!map_path.exists());

        // Zero creates and no pending blocks: no up-front map write either.
        let plan = plan_import(&input(vec![]), None, &map);
        execute_plan(&plan, &mut sink, &mut map, &map_path, false).unwrap();
        assert!(!map_path.exists());
    }

    #[test]
    fn unwritable_map_fails_before_any_create() {
        let tmp = tempfile::tempdir().unwrap();
        let map_path = tmp.path().join("missing-dir").join(ID_MAP_FILE);
        let mut map = IdMap::load(&map_path, "local", "command").unwrap();
        let plan = plan_import(&input(vec![t("A")]), None, &map);
        let mut sink = FakeSink::default();
        let err = execute_plan(&plan, &mut sink, &mut map, &map_path, false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("cannot write id map"), "{err}");
        assert!(err.contains("--map-file"), "{err}");
        assert!(sink.creates.is_empty());
    }

    #[test]
    fn id_map_load_rejects_mismatch_and_version() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(ID_MAP_FILE);
        IdMap::new("local", "github").save_atomic(&path).unwrap();
        let err = IdMap::load(&path, "local", "command")
            .unwrap_err()
            .to_string();
        assert!(err.contains("was written for local→github"), "{err}");
        assert!(err.contains("--map-file"), "{err}");
        fs::write(
            &path,
            r#"{"version":2,"origin":"local","target_source":"github"}"#,
        )
        .unwrap();
        let err = IdMap::load(&path, "local", "github")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported id-map version 2"), "{err}");
        // `applied_blocks` defaults to empty and round-trips as pairs.
        fs::write(
            &path,
            r#"{"version":1,"origin":"local","target_source":"github","entries":{"a":"b"}}"#,
        )
        .unwrap();
        let mut m = IdMap::load(&path, "local", "github").unwrap();
        assert!(m.applied_blocks.is_empty());
        m.applied_blocks.insert(("a".to_string(), "c".to_string()));
        m.save_atomic(&path).unwrap();
        let raw: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["applied_blocks"], serde_json::json!([["a", "c"]]));
    }
}
