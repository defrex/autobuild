//! Read-only projections shared by Mission Control and the command line.
use super::*;
use crate::board::Change;
use crate::tickets::identity::{SourceId, TicketKey};
use rusqlite::OptionalExtension;
use serde_json::{Value, json};

pub fn field<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("—")
}

impl Board {
    pub fn describe_change(&self, b: &Build, c: &Change, live: bool) -> Result<Value> {
        let (base, sha): (Option<String>, Option<String>) = self
            .conn()
            .query_row(
                "SELECT base,base_sha FROM change_origins WHERE change_id=?",
                [&c.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .unwrap_or_default();
        let mut v = serde_json::to_value(c)?;
        let e = self.inspect_evidence(c, live);
        v["repo"] = e["repo"].clone();
        v["build"] = json!(b.slug);
        v["base"] = json!(base);
        v["base_sha"] = json!(sha);
        let verification = match e["integrity"].as_str() {
            Some("invalid") => "invalid",
            Some("valid") if e["stale"] == true => "stale",
            Some("valid") if e["passed"] == false => "failed",
            Some("valid") if e["clean"] == false => "dirty",
            Some("valid") => "passed",
            _ => "missing",
        };
        v["verify_status"] = json!(verification);
        v["evidence"] = e;
        v["merged_sha"] = Value::Null;
        match Board::journal_for(self.conn(), &c.id) {
            Ok(Some(j)) if j.build_id == b.id => {
                v["effects_pending"] = json!(!j.is_complete());
                v["merged_sha"] = json!(j.merged_sha);
                v["journal_integrity"] = json!("valid");
            }
            Ok(None) if c.landing_state != "merged" => v["journal_integrity"] = json!("none"),
            _ => v["journal_integrity"] = json!("invalid"),
        }
        Ok(v)
    }

    pub fn inspect_build(&self, b: &Build, live: bool) -> Result<Value> {
        let mut row = serde_json::to_value(b)?;
        let mut stmt = self.conn().prepare_cached(
            "SELECT t.source_id,t.canonical_id,b.lead_instance_id,l.address,p.address,l.home,
             coalesce(bt.outcome,b.status),bt.build_id IS NOT NULL AND bt.completed_at IS NULL
             FROM builds b LEFT JOIN tickets t ON b.ticket_id=t.id
             LEFT JOIN instances l ON l.id=b.lead_instance_id
             LEFT JOIN instances p ON p.id=b.project_lead_instance_id
             LEFT JOIN build_terminals bt ON bt.build_id=b.id WHERE b.id=?",
        )?;
        let (status, mut pending): (String, bool) = stmt.query_row([&b.id], |r| {
            for (i, key) in [
                "source_id",
                "canonical_id",
                "lead_instance_id",
                "lead_address",
                "project_lead_address",
                "lead_home",
            ]
            .iter()
            .enumerate()
            {
                row[*key] = json!(r.get::<_, Option<String>>(i)?);
            }
            Ok((r.get(6)?, r.get(7)?))
        })?;
        row["ticket_ref"] = match (row["source_id"].as_str(), row["canonical_id"].as_str()) {
            (Some(s), Some(id)) => json!(TicketKey(SourceId(s.into()), id.into()).link()),
            _ => json!(b.ticket_id),
        };
        row["channel_id"] = json!(self.channel_for_build(&b.id)?);
        let mut changes = vec![];
        for c in self.list_changes(&b.id)? {
            let v = self.describe_change(b, &c, live)?;
            pending |= v["effects_pending"] == true;
            changes.push(v);
        }
        if let [c] = changes.as_slice()
            && c["verify_status"] == "invalid"
        {
            row["verify_status"] = json!("invalid");
        }
        row["delivery"] = delivery(&status, &changes, pending);
        row["changes"] = Value::Array(changes);
        Ok(row)
    }
    pub fn inspect_builds(&self, builds: &[Build]) -> Result<Vec<Value>> {
        builds
            .iter()
            .map(|b| self.inspect_build(b, false))
            .collect()
    }
}

fn delivery(status: &str, changes: &[Value], pending: bool) -> Value {
    let mut landed = 0;
    let mut failed = vec![];
    let mut labels = vec![];
    for c in changes {
        let name = field(c, "name");
        let detail = match field(c, "journal_integrity") {
            "valid" => {
                landed += 1;
                "landed".into()
            }
            "invalid" => {
                failed.push(name);
                "invalid landing evidence".into()
            }
            _ => {
                let check = field(c, "verify_status");
                if matches!(check, "failed" | "invalid" | "dirty") {
                    failed.push(name)
                }
                format!("verification {check}")
            }
        };
        labels.push(format!("{name} {detail}"));
    }
    let total = changes.len();
    let state = match status {
        "merged" => "completed",
        "aborted" => "aborted",
        _ if total == 0 => "planning",
        _ if landed == total => "awaiting_completion",
        _ if landed > 0 => "partial",
        _ => "in_progress",
    };
    json!({"state":state,"landed":landed,"total":total,"failed":failed,"summary":labels.join(", "),"effects_pending":pending})
}

pub fn summary(b: &Value) -> String {
    let d = &b["delivery"];
    format!(
        "{} {} · #{} · owner {} · Lead {} · {} {}/{} {}{}",
        field(b, "source_id"),
        field(b, "canonical_id"),
        field(b, "channel_id"),
        field(b, "project_lead_address"),
        field(b, "lead_address"),
        field(d, "state"),
        d["landed"],
        d["total"],
        field(d, "summary"),
        if d["effects_pending"] == true {
            " · effects pending"
        } else {
            ""
        }
    )
}
pub fn change_text(c: &Value) -> String {
    let e = &c["evidence"];
    format!(
        "{} · repo {} ({}) · {} → target {}\n  {}\n  HEAD {} · PR {} {} {} · {} {}\n  verification {} · receipt {}{}",
        field(c, "name"),
        field(c, "repo"),
        field(c, "repository_id"),
        field(c, "branch"),
        field(c, "target_branch"),
        field(c, "worktree_path"),
        field(c, "head_sha"),
        c["pr_number"]
            .as_i64()
            .map_or_else(|| "—".to_owned(), |n| format!("#{n}")),
        field(c, "pr_state"),
        field(c, "pr_url"),
        if c["journal_integrity"] == "invalid" {
            "invalid landing evidence"
        } else {
            field(c, "landing_state")
        },
        field(c, "merged_sha"),
        field(c, "verify_status"),
        field(e, "receipt_id"),
        if e["log_available"] == false {
            " (log unavailable)"
        } else {
            ""
        }
    )
}

pub fn agent_text(a: &Value) -> String {
    let mut text = format!(
        "@{} · {} · {} · {}\n  instance {} · home {} · requested {}\n  assignment {} · {} · result {}\n  build {} · change {} {}\n  hold {} · role pause {} · held turns {}",
        field(a, "address"),
        field(a, "role"),
        field(a, "kind"),
        field(a, "lifecycle"),
        field(a, "instance_id"),
        field(a, "home"),
        field(a, "requested"),
        field(a, "assignment_id"),
        field(a, "state"),
        field(a, "result"),
        field(a, "build_id"),
        field(a, "change"),
        field(a, "change_id"),
        field(a, "hold"),
        field(a, "role_pause"),
        a["held_turns"]
    );
    if let Some(turns) = a["recent_turns"].as_array() {
        text.push_str("\nRecent turns");
        for t in turns {
            text.push_str(&format!(
                "\n  {} {} {} #{}",
                field(t, "started_at"),
                field(t, "id"),
                field(t, "status"),
                field(t, "channel")
            ));
        }
    }
    text
}
