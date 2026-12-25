// src/endpoint_store/kill_switch.rs
//
// The emergency kill switch: a workspace admin switches off one endpoint, a
// whole group of endpoints, or every endpoint of the workspace, and switches
// them back on.
//
// A tenant's tools are derived from its endpoints, so the flags sit on the
// endpoint (`endpoints.disabled_at`), the group (`api_groups.disabled_at`) and
// the workspace (`tenants.endpoints_disabled_at`). The three are independent:
// "disable all" never rewrites the other two, so switching all back on restores
// exactly the endpoints and groups that were off before.
//
// This module is the one place that decides whether a tool is off. The store
// consults it wherever a tool is listed or looked up (`list_mcp_tools`,
// `get_mcp_tool`, the MCP instructions), and those are the only ways the
// gateway reaches a tool, whatever the channel (MCP, WhatsApp, Telegram, Teams,
// the assistant, the dashboard's tool test). Hiding a toggle in the UI does
// nothing here: the refusal comes from the data.
//
// Precedence, broadest first, decides what is reported when several apply:
// all > group > endpoint.

use crate::app_log;
use crate::endpoint_store::tenant_management::get_default_tenant;
use crate::endpoint_store::{EndpointStore, StoreError};
use crate::endpoint_store::db_helpers::ResultExt;
use chrono::{DateTime, Utc};
use serde::Serialize;
use slug::slugify;
use std::collections::HashMap;

/// What a refused caller is told, whatever the channel.
pub const DISABLED_MESSAGE: &str = "This endpoint has been disabled by a workspace admin.";

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Disabled {
    /// "all" | "group" | "endpoint": the broadest switch that applies.
    pub scope: &'static str,
    pub by: String,
    pub at: String,
}

impl Disabled {
    /// The body the store answers a refused lookup with, and the gateway reads.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "success": false,
            "error": "tool_disabled",
            "message": DISABLED_MESSAGE,
            "scope": self.scope,
            "disabled_by": self.by,
            "disabled_at": self.at,
        })
    }
}

/// One endpoint as the resolver sees it.
#[derive(Debug, Clone)]
pub struct EndpointRow {
    pub group_id: String,
    pub group_name: String,
    pub endpoint_id: String,
    pub endpoint_text: String,
    pub group_disabled: Option<(String, String)>,    // (by, at)
    pub endpoint_disabled: Option<(String, String)>, // (by, at)
}

pub fn tool_name_of(group_name: &str, endpoint_text: &str) -> String {
    slugify(format!("{} {}", group_name, endpoint_text))
}

/// Every switch of one workspace, ready to answer "is this tool off?".
#[derive(Debug, Clone, Default)]
pub struct Switches {
    all: Option<(String, String)>,
    by_tool: HashMap<String, Disabled>,
}

impl Switches {
    pub fn resolve(all: Option<(String, String)>, rows: &[EndpointRow]) -> Self {
        let mut by_tool = HashMap::new();
        for r in rows {
            let hit = r
                .group_disabled
                .as_ref()
                .map(|(by, at)| Disabled { scope: "group", by: by.clone(), at: at.clone() })
                .or_else(|| {
                    r.endpoint_disabled
                        .as_ref()
                        .map(|(by, at)| Disabled { scope: "endpoint", by: by.clone(), at: at.clone() })
                });
            if let Some(d) = hit {
                let name = tool_name_of(&r.group_name, &r.endpoint_text);
                if !name.is_empty() {
                    by_tool.insert(name, d);
                }
            }
        }
        Self { all, by_tool }
    }

    /// Why this tool is off, or `None` when it is on.
    pub fn disabled(&self, tool_name: &str) -> Option<Disabled> {
        if let Some((by, at)) = &self.all {
            return Some(Disabled { scope: "all", by: by.clone(), at: at.clone() });
        }
        self.by_tool.get(tool_name).cloned()
    }
}

fn stamp(by: Option<String>, at: Option<DateTime<Utc>>) -> Option<(String, String)> {
    at.map(|t| (by.unwrap_or_default(), t.to_rfc3339()))
}

async fn load_endpoints(
    client: &crate::infra::db::PgConnection,
    tenant_id: &str,
) -> Result<Vec<EndpointRow>, StoreError> {
    let rows = client
        .query(
            "SELECT g.id, g.name, e.id, e.text,
                    g.disabled_by, g.disabled_at, e.disabled_by, e.disabled_at
               FROM api_groups g
               JOIN endpoints e ON e.group_id = g.id
              WHERE g.tenant_id = $1
              ORDER BY g.name, e.text",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;
    Ok(rows
        .into_iter()
        .map(|r| EndpointRow {
            group_id: r.get(0),
            group_name: r.get(1),
            endpoint_id: r.get(2),
            endpoint_text: r.get(3),
            group_disabled: stamp(r.get(4), r.get(5)),
            endpoint_disabled: stamp(r.get(6), r.get(7)),
        })
        .collect())
}

async fn load_all_flag(
    client: &crate::infra::db::PgConnection,
    tenant_id: &str,
) -> Result<Option<(String, String)>, StoreError> {
    let row = client
        .query_opt(
            "SELECT endpoints_disabled_by, endpoints_disabled_at FROM tenants WHERE id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;
    Ok(row.and_then(|r| stamp(r.get(0), r.get(1))))
}

/// The workspace's switches, read fresh from the database on every call: a
/// change must take effect on the very next request, so nothing is cached.
pub async fn load(store: &EndpointStore, tenant_id: &str) -> Result<Switches, StoreError> {
    let client = store.get_admin_conn().await?;
    let all = load_all_flag(&client, tenant_id).await?;
    // With everything off the per-endpoint answer is irrelevant.
    let rows = if all.is_some() { Vec::new() } else { load_endpoints(&client, tenant_id).await? };
    Ok(Switches::resolve(all, &rows))
}

// ── Reading the state, for the dashboard ──────────────────────────────────────

fn disabled_json(d: &Option<(String, String)>) -> serde_json::Value {
    match d {
        Some((by, at)) => serde_json::json!({ "by": by, "at": at }),
        None => serde_json::Value::Null,
    }
}

/// Members who may flip the switch.
pub(crate) fn can_change(role: &str) -> bool {
    matches!(role, "owner" | "admin")
}

pub(crate) struct Caller {
    pub(crate) tenant_id: String,
    pub(crate) role: String,
}

pub(crate) async fn caller(store: &EndpointStore, email: &str) -> Result<Caller, StoreError> {
    let tenant = get_default_tenant(store, email).await?;
    let client = store.get_admin_conn().await?;
    let row = client
        .query_opt(
            "SELECT role FROM tenant_users WHERE tenant_id = $1 AND LOWER(email) = LOWER($2)",
            &[&tenant.id, &email],
        )
        .await
        .to_store_error()?;
    match row {
        Some(r) => Ok(Caller { tenant_id: tenant.id, role: r.get(0) }),
        None => Err(StoreError::NotFound("You are not a member of this workspace".into())),
    }
}

/// The caller's workspace: every group and endpoint with its own flag, the
/// workspace flag, and the recent changes.
pub async fn status(store: &EndpointStore, email: &str) -> Result<serde_json::Value, StoreError> {
    let c = caller(store, email).await?;
    let client = store.get_admin_conn().await?;
    let all = load_all_flag(&client, &c.tenant_id).await?;
    let rows = load_endpoints(&client, &c.tenant_id).await?;
    let switches = Switches::resolve(all.clone(), &rows);

    let mut groups: Vec<serde_json::Value> = Vec::new();
    for r in &rows {
        let tool = tool_name_of(&r.group_name, &r.endpoint_text);
        let endpoint = serde_json::json!({
            "id": r.endpoint_id,
            "name": r.endpoint_text,
            "tool_name": tool,
            "disabled": disabled_json(&r.endpoint_disabled),
            "effective": switches.disabled(&tool).map(|d| d.scope),
        });
        match groups.last_mut().filter(|g| g["id"] == r.group_id.as_str()) {
            Some(g) => g["endpoints"].as_array_mut().unwrap().push(endpoint),
            None => groups.push(serde_json::json!({
                "id": r.group_id,
                "name": r.group_name,
                "disabled": disabled_json(&r.group_disabled),
                "endpoints": [endpoint],
            })),
        }
    }

    let audit = client
        .query(
            "SELECT actor_email, action, scope, target_name, created_at
               FROM endpoint_switch_audit
              WHERE tenant_id = $1
              ORDER BY created_at DESC, id DESC
              LIMIT 50",
            &[&c.tenant_id],
        )
        .await
        .to_store_error()?
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "actor": r.get::<_, String>(0),
                "action": r.get::<_, String>(1),
                "scope": r.get::<_, String>(2),
                "target": r.get::<_, Option<String>>(3),
                "at": r.get::<_, DateTime<Utc>>(4).to_rfc3339(),
            })
        })
        .collect::<Vec<_>>();

    Ok(serde_json::json!({
        "success": true,
        "tenant_id": c.tenant_id,
        "role": c.role,
        "can_change": can_change(&c.role),
        "all_disabled": disabled_json(&all),
        "groups": groups,
        "audit": audit,
    }))
}

// ── Changing the state ────────────────────────────────────────────────────────

#[derive(Debug)]
pub enum SwitchError {
    Forbidden(String),
    Invalid(String),
    NotFound(String),
    Store(StoreError),
}

impl From<StoreError> for SwitchError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

impl From<tokio_postgres::Error> for SwitchError {
    fn from(e: tokio_postgres::Error) -> Self {
        Self::Store(StoreError::Database(e.to_string()))
    }
}

/// Switch one endpoint, one group or the whole workspace off or on, as `email`.
///
/// Only an owner or admin may. The flag change and its audit row commit
/// together, so there is never a change without its record. Switching something
/// that is already in the wanted state changes nothing and records nothing.
pub async fn set(
    store: &EndpointStore,
    email: &str,
    scope: &str,
    target_id: Option<&str>,
    disabled: bool,
) -> Result<serde_json::Value, SwitchError> {
    let c = caller(store, email).await?;
    if !can_change(&c.role) {
        return Err(SwitchError::Forbidden(
            "Only a workspace owner or admin can disable or enable endpoints".into(),
        ));
    }
    let actor = email.trim().to_lowercase();

    let mut client = store.get_admin_conn().await?;
    let tx = client.transaction().await?;

    let (table_sql, target_name): (Option<&str>, Option<String>) = match scope {
        "all" => (None, None),
        "group" | "endpoint" => {
            let id = target_id
                .filter(|s| !s.is_empty())
                .ok_or_else(|| SwitchError::Invalid("Missing the id of the group or endpoint".into()))?;
            let (lookup, update) = if scope == "group" {
                (
                    "SELECT name FROM api_groups WHERE id = $1 AND tenant_id = $2",
                    "UPDATE api_groups SET disabled_at = $3, disabled_by = $4 WHERE id = $1 AND tenant_id = $2",
                )
            } else {
                (
                    "SELECT g.name || ' / ' || e.text FROM endpoints e
                       JOIN api_groups g ON g.id = e.group_id
                      WHERE e.id = $1 AND g.tenant_id = $2",
                    "UPDATE endpoints SET disabled_at = $3, disabled_by = $4
                      WHERE id = $1 AND group_id IN (SELECT id FROM api_groups WHERE tenant_id = $2)",
                )
            };
            let name: Option<String> = tx
                .query_opt(lookup, &[&id, &c.tenant_id])
                .await?
                .map(|r| r.get(0));
            let name = name.ok_or_else(|| {
                SwitchError::NotFound(format!("No such {} in this workspace", scope))
            })?;
            (Some(update), Some(name))
        }
        other => return Err(SwitchError::Invalid(format!("Unknown scope '{}'", other))),
    };

    let at: Option<DateTime<Utc>> = if disabled { Some(Utc::now()) } else { None };
    let by: Option<&str> = if disabled { Some(actor.as_str()) } else { None };

    // Already in the wanted state? Then there is nothing to change or record.
    let was_off = match (scope, target_id) {
        ("all", _) => tx
            .query_one("SELECT endpoints_disabled_at IS NOT NULL FROM tenants WHERE id = $1 FOR UPDATE", &[&c.tenant_id])
            .await?
            .get::<_, bool>(0),
        ("group", Some(id)) => tx
            .query_one("SELECT disabled_at IS NOT NULL FROM api_groups WHERE id = $1", &[&id])
            .await?
            .get::<_, bool>(0),
        (_, Some(id)) => tx
            .query_one("SELECT disabled_at IS NOT NULL FROM endpoints WHERE id = $1", &[&id])
            .await?
            .get::<_, bool>(0),
        _ => false,
    };
    if was_off == disabled {
        tx.rollback().await?;
        return Ok(serde_json::json!({ "success": true, "changed": false }));
    }

    match (table_sql, target_id) {
        (Some(update), Some(id)) => {
            tx.execute(update, &[&id, &c.tenant_id, &at, &by]).await?;
        }
        _ => {
            tx.execute(
                "UPDATE tenants SET endpoints_disabled_at = $2, endpoints_disabled_by = $3 WHERE id = $1",
                &[&c.tenant_id, &at, &by],
            )
            .await?;
        }
    }

    tx.execute(
        "INSERT INTO endpoint_switch_audit (tenant_id, actor_email, action, scope, target_id, target_name)
         VALUES ($1, $2, $3, $4, $5, $6)",
        &[
            &c.tenant_id,
            &actor,
            &(if disabled { "disable" } else { "enable" }),
            &scope,
            &target_id,
            &target_name,
        ],
    )
    .await?;
    tx.commit().await?;

    app_log!(
        warn,
        tenant_id = %c.tenant_id,
        actor = %actor,
        scope = %scope,
        disabled = disabled,
        "Endpoint kill switch changed"
    );
    Ok(serde_json::json!({ "success": true, "changed": true }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(group: &str, text: &str, g_off: bool, e_off: bool) -> EndpointRow {
        let stamp = |by: &str| Some((by.to_string(), "2026-12-17T10:00:00+00:00".to_string()));
        EndpointRow {
            group_id: format!("g-{group}"),
            group_name: group.into(),
            endpoint_id: format!("e-{text}"),
            endpoint_text: text.into(),
            group_disabled: if g_off { stamp("grace@x.io") } else { None },
            endpoint_disabled: if e_off { stamp("eve@x.io") } else { None },
        }
    }

    #[test]
    fn nothing_is_off_by_default() {
        let s = Switches::resolve(None, &[row("Orders", "List orders", false, false)]);
        assert!(s.disabled("orders-list-orders").is_none());
    }

    #[test]
    fn one_endpoint_off_leaves_its_neighbour_on() {
        let s = Switches::resolve(
            None,
            &[row("Orders", "List orders", false, true), row("Orders", "Get order", false, false)],
        );
        assert_eq!(s.disabled("orders-list-orders").unwrap().scope, "endpoint");
        assert!(s.disabled("orders-get-order").is_none());
    }

    #[test]
    fn a_group_switch_covers_every_endpoint_in_it() {
        let s = Switches::resolve(
            None,
            &[row("Orders", "List orders", true, false), row("Orders", "Get order", true, false), row("Users", "List", false, false)],
        );
        assert_eq!(s.disabled("orders-list-orders").unwrap().scope, "group");
        assert_eq!(s.disabled("orders-get-order").unwrap().scope, "group");
        assert!(s.disabled("users-list").is_none());
    }

    #[test]
    fn disable_all_overrides_individual_flags_without_touching_them() {
        let rows = [row("Orders", "List orders", false, true), row("Users", "List", false, false)];
        let all = Some(("owen@x.io".to_string(), "2026-12-17T11:00:00+00:00".to_string()));
        let off = Switches::resolve(all, &rows);
        let d = off.disabled("users-list").unwrap();
        assert_eq!((d.scope, d.by.as_str()), ("all", "owen@x.io"));
        assert_eq!(off.disabled("orders-list-orders").unwrap().scope, "all");
        // Even a tool no endpoint knows about is off.
        assert!(off.disabled("anything-else").is_some());

        // Re-enabling all gives back exactly the earlier individual states.
        let on = Switches::resolve(None, &rows);
        assert_eq!(on.disabled("orders-list-orders").unwrap().scope, "endpoint");
        assert!(on.disabled("users-list").is_none());
    }

    #[test]
    fn the_refusal_names_who_and_says_workspace_admin() {
        let d = Disabled { scope: "all", by: "owen@x.io".into(), at: "t".into() };
        let j = d.to_json();
        assert_eq!(j["error"], "tool_disabled");
        assert!(j["message"].as_str().unwrap().contains("disabled by a workspace admin"));
        assert_eq!(j["disabled_by"], "owen@x.io");
    }

    #[test]
    fn only_owners_and_admins_may_flip_it() {
        assert!(can_change("owner") && can_change("admin"));
        assert!(!can_change("member") && !can_change("consumer"));
    }
}
