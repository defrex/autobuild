//! Assignees (tickets.md §6.5): a Linear issue has at most one assignee,
//! handled as the user's `displayName` (unique per organization). Write
//! inputs accept a display name, an email, or `me` (the API key's user).

use serde::Deserialize;
use serde_json::json;

use crate::error::AdapterError;
use crate::ops::{Api, Ctx, lock};
use crate::queries;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UserInfo {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub email: String,
}

/// Users whose display name or email equals `name` (case-insensitive).
pub fn find(_ctx: &Ctx, api: &Api<'_>, name: &str) -> Result<Vec<UserInfo>, AdapterError> {
    let r = api.q("AbUsers", queries::USERS, json!({ "name": name }))?;
    r.data
        .get("users")
        .and_then(|c| c.get("nodes"))
        .map(|n| serde_json::from_value(n.clone()))
        .transpose()
        .map_err(|e| AdapterError::upstream(format!("linear AbUsers: unexpected shape: {e}")))
        .map(Option::unwrap_or_default)
}

/// Resolves a write input to a user: `me`, else a display name, else an
/// email; unknown is `-32002`. Memoized (positive only).
pub fn resolve(ctx: &Ctx, api: &Api<'_>, name: &str) -> Result<UserInfo, AdapterError> {
    if name == "me" {
        let v = ctx.viewer(api)?;
        return Ok(UserInfo {
            id: v.id,
            display_name: v.display_name,
            email: String::new(),
        });
    }
    let key = name.to_lowercase();
    if let Some(u) = lock(&ctx.users).get(&key).cloned() {
        return Ok(u);
    }
    let users = find(ctx, api, name)?;
    let found = users
        .iter()
        .find(|u| u.display_name.eq_ignore_ascii_case(name))
        .or_else(|| users.iter().find(|u| u.email.eq_ignore_ascii_case(name)))
        .cloned()
        .ok_or_else(|| {
            AdapterError::invalid_input(format!(
                "unknown Linear user `{}` (use a display name, an email, or `me`)",
                ab_ticket_protocol::sanitize_display(name)
            ))
        })?;
    lock(&ctx.users).insert(key, found.clone());
    Ok(found)
}

/// The single assignee a write sets: `Ok(None)` clears, more than one is
/// refused (`-32002`).
pub fn single(names: &[String]) -> Result<Option<&str>, AdapterError> {
    let mut uniq: Vec<&str> = Vec::new();
    for n in names {
        let n = n.trim();
        if n.is_empty() {
            return Err(AdapterError::invalid_input(
                "assignee names must be non-empty",
            ));
        }
        if !uniq.iter().any(|u| u.eq_ignore_ascii_case(n)) {
            uniq.push(n);
        }
    }
    match uniq.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        _ => Err(AdapterError::invalid_input(
            "Linear issues have a single assignee; pass at most one",
        )),
    }
}
