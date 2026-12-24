// src/admin/tenant_overview.rs
//
// The platform-wide view of how every tenant is wired up.
//
// Internal (X-Internal-Secret):
//   GET /api/internal/tenants/overview?q=&view=&sort=&dir=&page=&page_size=&export=
//
// This exists because the settings that decide whether a tenant actually works
// are spread across four tables, and until now the only way to see them together
// was a hand-written SQL join against production. Every column here is one that
// has silently broken a connector: a missing mcp_client_id means Claude has no
// client to name, neither sign-in method configured means the OAuth step is
// refused outright, and groups sitting in a different tenant than the connector
// reads from means the tools simply are not there.
//
// Read-only, and it deliberately carries no secrets: whether a downstream
// credential exists, never the credential.

use crate::app_log;
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::EndpointStore;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use crate::endpoint_store::tenant_management::{NAME_INDEX, NAME_TAKEN, NAME_TAKEN_SQL};
use slug::slugify;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

fn check_internal_secret(req: &HttpRequest) -> bool {
    let expected = match std::env::var("API0_INTERNAL_SECRET") {
        Ok(s) if !s.is_empty() => s,
        _ => return false,
    };
    req.headers()
        .get("X-Internal-Secret")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == expected)
        .unwrap_or(false)
}

/// Paging and filtering for the overview. Every tenant is diagnosed on each
/// call — that is what makes the summary counts and the "needs attention"
/// filter cover the whole platform — but only the requested page carries its
/// member list, which is the part that grows with the user base.
#[derive(Debug, serde::Deserialize)]
pub struct OverviewQuery {
    /// Matches name, id, MCP client id or an owner's email.
    pub q: Option<String>,
    /// in_use (default) | attention | risk | empty | all
    pub view: Option<String>,
    /// A column: name (default) | client_id | security | plan | billing | signin
    /// | chats | can_connect | members | groups | endpoints | tools | keys
    pub sort: Option<String>,
    /// asc | desc; each column has its own default.
    pub dir: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
    /// Set to 1 for every matching tenant in one page (the dashboard's copy).
    pub export: Option<u8>,
}

const MAX_PAGE_SIZE: i64 = 200;
const MAX_EXPORT_ROWS: i64 = 10_000;

/// The columns diagnosis needs, for one tenant.
struct TenantFacts {
    name: String,
    mcp_client_id: Option<String>,
    google_client_id: Option<String>,
    allow_api0_signin: bool,
    /// Its own identity provider (Entra, Okta…), complete enough for the gateway
    /// to send people there.
    has_idp: bool,
    member_count: i64,
    group_count: i64,
    endpoint_count: i64,
    mcp_tool_count: i64,
    api_key_count: i64,
    consumer_count: i64,
    has_downstream_auth: bool,
    /// Nobody ever set anything up in it ([`UNTOUCHED`]): what the Empty view
    /// lists and the prune removes.
    untouched: bool,
}

fn filled(v: &Option<String>) -> bool {
    v.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
}

impl TenantFacts {
    /// Will the gateway mint an OAuth code for this tenant?
    fn can_sign_in(&self) -> bool {
        self.has_idp || filled(&self.google_client_id) || self.allow_api0_signin
    }

    /// Meant to be connected to at all. A personal tenant nobody has touched is
    /// unused, not misconfigured — flagging those buries the ones that matter.
    fn in_use(&self) -> bool {
        filled(&self.mcp_client_id)
            || self.endpoint_count > 0
            || self.mcp_tool_count > 0
            || self.group_count > 0
    }
}

/// What is wrong with a tenant, worst first, as `{severity, text}`.
fn diagnose(t: &TenantFacts, leaks: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    let mut push = |severity: &str, text: String| {
        out.push(serde_json::json!({"severity": severity, "text": text}));
    };

    // forward_identity defaults to on, so a third-party tool leaks until somebody
    // remembers to switch it off — and nothing fails while it does.
    if !leaks.is_empty() {
        let mut hosts: Vec<&str> = leaks.iter().filter_map(|l| l["host"].as_str()).collect();
        let mut seen = HashSet::new();
        hosts.retain(|h| seen.insert(*h));
        let sample: Vec<&str> = leaks.iter().take(3).filter_map(|l| l["tool"].as_str()).collect();
        let more = if leaks.len() > 3 { format!(", +{} more", leaks.len() - 3) } else { String::new() };
        push(
            "risk",
            format!(
                "{} tool{} send the caller's email and workspace identifiers to {} ({}{}). \
                 Set forward_identity: false on them.",
                leaks.len(),
                if leaks.len() == 1 { "" } else { "s" },
                hosts.join(", "),
                sample.join(", "),
                more
            ),
        );
    }

    if t.name.contains('@') {
        push("warn", "Named after an email address — rename it to something readable.".into());
    }

    if !t.in_use() {
        return out;
    }

    if !filled(&t.mcp_client_id) {
        push("warn", "No Client ID — Claude has nothing to name this tenant with.".into());
    } else if !t.can_sign_in() {
        push(
            "warn",
            "No sign-in method — the OAuth step is refused (\"no sign-in method configured\").".into(),
        );
    }

    if t.endpoint_count == 0 && t.mcp_tool_count == 0 {
        push("warn", "No endpoints and no registered tools — a connector would list nothing.".into());
    }

    out
}

fn has_risk(findings: &[serde_json::Value]) -> bool {
    findings.iter().any(|f| f["severity"] == "risk")
}

/// Whether a tenant belongs in `view`. Unknown views fall back to in_use.
fn in_view(view: &str, facts: &TenantFacts, findings: &[serde_json::Value]) -> bool {
    match view {
        "all" => true,
        "empty" => facts.untouched,
        "attention" => !findings.is_empty(),
        "risk" => has_risk(findings),
        _ => !facts.untouched,
    }
}

/// What a tenant sorts on: a text, then a number. Pure counts leave the text empty.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SortKey(String, i64);

/// A column's key for one row of the overview, None when the row has nothing
/// there (those go last whichever way the column sorts), and whether the column
/// sorts descending unless told otherwise. Unknown columns sort by name.
fn sort_key(sort: &str, t: &serde_json::Value) -> (Option<SortKey>, bool) {
    let text = |v: &serde_json::Value| {
        v.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| SortKey(s.to_lowercase(), 0))
    };
    let count = |k: &str| t[k].as_i64().unwrap_or(0);
    let num = |n: i64| Some(SortKey(String::new(), n));
    let filled = |k: &str| t[k].as_str().is_some_and(|s| !s.trim().is_empty());
    match sort {
        "client_id" => (text(&t["mcp_client_id"]), false),
        // The words the dashboard shows, not the mode's id.
        "security" => {
            let label = match t["auth_mode"].as_str().unwrap_or("none") {
                "none" => "none",
                "static_bearer" => "static bearer",
                "header_injection" => "header injection",
                "google_sa" => "google service account",
                "per_user" => "per-user credential",
                "per_user_oauth" => "per-user oauth",
                "client_credentials" => "oauth client credentials",
                other => other,
            };
            (Some(SortKey(label.into(), 0)), false)
        }
        "plan" => (text(&t["plan"]["name"]), false),
        // Per user, then tenant-paid by balance.
        "billing" => (
            Some(SortKey(t["billing_mode"].as_str().unwrap_or("").into(), count("credit_balance"))),
            true,
        ),
        "signin" => {
            let methods = filled("google_client_id") as i64
                + filled("idp_issuer") as i64
                + t["allow_api0_signin"].as_bool().unwrap_or(false) as i64;
            (num(methods), true)
        }
        "chats" => {
            let claude = filled("mcp_client_id") && t["can_sign_in"].as_bool().unwrap_or(false);
            let chats = t["connected_channels"].as_array().map_or(0, |c| c.len()) as i64;
            (num(chats + claude as i64), true)
        }
        "can_connect" => (num(t["can_sign_in"].as_bool().unwrap_or(false) as i64), true),
        // Owners and members first, consumers to break ties.
        "members" => (num(count("member_count") * 1_000_000 + count("consumer_count")), true),
        "groups" => (num(count("group_count")), true),
        "endpoints" => (num(count("endpoint_count")), true),
        "tools" => (num(count("mcp_tool_count")), true),
        "keys" => (num(count("api_key_count")), true),
        _ => (text(&t["name"]), false),
    }
}

/// Sorts the matching tenants by a column. Stable: rows that tie keep the
/// query's order, by name then id.
fn sort_tenants(rows: &mut [serde_json::Value], sort: &str, dir: Option<&str>) {
    let desc = match dir {
        Some("asc") => false,
        Some("desc") => true,
        _ => sort_key(sort, &serde_json::Value::Null).1,
    };
    rows.sort_by_cached_key(|t| {
        let key = sort_key(sort, t).0;
        // Missing values last either way; Reverse flips only the present ones.
        match key {
            Some(k) if desc => (0, std::cmp::Reverse(Some(k)), None),
            Some(k) => (0, std::cmp::Reverse(None), Some(k)),
            None => (1, std::cmp::Reverse(None), None),
        }
    });
}

/// GET /api/internal/tenants/overview?q=&view=&sort=&dir=&page=&page_size=&export=
pub async fn tenants_overview(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<OverviewQuery>,
) -> impl Responder {
    if !check_internal_secret(&req) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "error": "Unauthorized"}));
    }

    let needle = query.q.as_deref().map(str::trim).unwrap_or("").to_lowercase();
    let view = query.view.as_deref().map(str::trim).unwrap_or("in_use").to_string();
    let export = query.export == Some(1);
    let page_size = if export {
        MAX_EXPORT_ROWS
    } else {
        query.page_size.unwrap_or(50).clamp(1, MAX_PAGE_SIZE)
    };
    let page = if export { 1 } else { query.page.unwrap_or(1).max(1) };

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "tenants_overview: no connection");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    // One row per tenant, with the counts that answer "is anything actually
    // there?" — subqueries rather than joins so a tenant with no groups, no
    // members or no tools still appears rather than dropping out. No member
    // lists here: those are fetched for the returned page only.
    let rows = client
        .query(
            &format!("SELECT
                 t.id,
                 t.name,
                 t.credit_balance,
                 t.created_at,
                 t.mcp_client_id,
                 t.google_client_id,
                 t.allow_api0_signin,
                 (SELECT count(*) FROM tenant_users tu
                   WHERE tu.tenant_id = t.id AND tu.role <> 'consumer'),
                 (SELECT count(*) FROM api_groups g WHERE g.tenant_id = t.id),
                 (SELECT count(*) FROM endpoints e
                    JOIN api_groups g2 ON e.group_id = g2.id
                   WHERE g2.tenant_id = t.id),
                 (SELECT count(*) FROM mcp_tools m
                   WHERE m.tenant_id = t.id AND m.is_active = true),
                 (SELECT count(*) FROM api_keys k WHERE k.tenant_id = t.id),
                 d.tenant_id IS NOT NULL,
                 (SELECT string_agg(tu2.email, ', ' ORDER BY tu2.email)
                    FROM tenant_users tu2
                   WHERE tu2.tenant_id = t.id AND tu2.role = 'owner'),
                 -- Security profile. Never the credential itself, only its shape:
                 -- which mode, and whether the pieces that mode needs are present.
                 d.auth_mode,
                 d.per_user_scheme,
                 d.per_user_header,
                 d.per_user_verify_url,
                 -- Saves write only the sealed columns; the plaintext ones remain
                 -- for rows that have not been through the legacy migration.
                 d.bearer_token IS NOT NULL OR d.bearer_token_enc IS NOT NULL,
                 d.service_account_json IS NOT NULL OR d.service_account_json_enc IS NOT NULL,
                 d.custom_headers IS NOT NULL OR d.custom_headers_enc IS NOT NULL,
                 d.updated_at,
                 -- Consumers reach this tenant's tools through a connector but
                 -- have no authority over it, so they are counted separately.
                 (SELECT count(*) FROM tenant_users tu4
                   WHERE tu4.tenant_id = t.id AND tu4.role = 'consumer'),
                 -- Who pays for its paid tools (payment::tenant_billing).
                 t.billing_mode,
                 -- How its people sign in to api0, when it has its own provider.
                 t.idp_issuer,
                 t.idp_client_id,
                 t.idp_client_secret IS NOT NULL,
                 d.oauth_client_secret_enc IS NOT NULL,
                 -- Identifies the provider; a URL, not a credential.
                 COALESCE(d.oauth_authorize_url, d.oauth_token_url),
                 -- WhatsApp keeps its own table; the other chats share one.
                 ARRAY(SELECT 'whatsapp'::varchar FROM whatsapp_channels w WHERE w.tenant_id = t.id
                       UNION ALL
                       SELECT mc.channel FROM messaging_channels mc WHERE mc.tenant_id = t.id),
                 -- Its live tenant plan, if any.
                 lp.plan_id,
                 lp.name,
                 lp.on_stripe,
                 {UNTOUCHED}
             FROM tenants t
             -- The default connection only: a tenant with named connections
             -- would otherwise appear once per connection.
             LEFT JOIN tenant_downstream_auth d
                    ON d.tenant_id = t.id AND d.connection_name = 'default'
             LEFT JOIN LATERAL (
                 SELECT ws.plan_id, wp.name, ws.stripe_customer_id <> '' AS on_stripe
                   FROM workspace_subscriptions ws
                   JOIN workspace_plans wp ON wp.id = ws.plan_id
                  WHERE ws.tenant_id = t.id AND ws.status IN ('active', 'trialing')
                    AND ws.period_end > NOW()
                  ORDER BY ws.period_end DESC
                  LIMIT 1
             ) lp ON TRUE
             ORDER BY lower(t.name), t.id"),
            &[],
        )
        .await
        .to_store_error();

    let rows = match rows {
        Ok(r) => r,
        Err(e) => {
            app_log!(error, error = %e, "tenants_overview: query failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    let own_hosts = first_party_hosts();
    let mut leaks = match identity_leaks(&client, &own_hosts).await {
        Ok(l) => l,
        Err(e) => {
            app_log!(error, error = %e, "tenants_overview: identity leak query failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    // Diagnose everyone, count, then keep the matches.
    let (mut empty, mut attention, mut risk) = (0i64, 0i64, 0i64);
    let mut matching: Vec<serde_json::Value> = Vec::new();
    for r in &rows {
        let id: String = r.get(0);
        let tenant_leaks = leaks.remove(&id).unwrap_or_default();
        let has_bearer = r.get::<_, Option<bool>>(18).unwrap_or(false);
        let has_sa = r.get::<_, Option<bool>>(19).unwrap_or(false);
        let has_headers = r.get::<_, Option<bool>>(20).unwrap_or(false);
        let auth_mode = r.get::<_, Option<String>>(14).unwrap_or_else(|| "none".to_string());
        let idp_issuer: Option<String> = r.get(24);
        let idp_client_id: Option<String> = r.get(25);
        let has_oauth_secret = r.get::<_, Option<bool>>(27).unwrap_or(false);
        let facts = TenantFacts {
            name: r.get(1),
            mcp_client_id: r.get(4),
            google_client_id: r.get(5),
            allow_api0_signin: r.get(6),
            // The same test as the gateway's get_tenant_idp.
            has_idp: idp_issuer.is_some() && idp_client_id.is_some(),
            member_count: r.get(7),
            group_count: r.get(8),
            endpoint_count: r.get(9),
            mcp_tool_count: r.get(10),
            api_key_count: r.get(11),
            has_downstream_auth: r.get(12),
            consumer_count: r.get(22),
            untouched: r.get(33),
        };
        let findings = diagnose(&facts, &tenant_leaks);
        empty += facts.untouched as i64;
        attention += !findings.is_empty() as i64;
        risk += has_risk(&findings) as i64;

        if !in_view(&view, &facts, &findings) {
            continue;
        }
        let owners: Option<String> = r.get(13);
        if !needle.is_empty()
            && ![Some(&facts.name), Some(&id), facts.mcp_client_id.as_ref(), owners.as_ref()]
                .iter()
                .flatten()
                .any(|f| f.to_lowercase().contains(&needle))
        {
            continue;
        }

        matching.push(serde_json::json!({
            "id": id,
            "name": facts.name,
            "credit_balance": r.get::<_, i64>(2),
            // 'tenant': the balance above pays for every call made with its keys;
            // 'user': each caller pays from their own plan, and the balance is unused.
            "billing_mode": r.get::<_, String>(23),
            // Its live tenant plan: null when it has none.
            "plan": r.get::<_, Option<String>>(30).map(|id| serde_json::json!({
                "id": id,
                "name": r.get::<_, Option<String>>(31),
                "on_stripe": r.get::<_, Option<bool>>(32).unwrap_or(false),
            })),
            "created_at": r.get::<_, chrono::DateTime<chrono::Utc>>(3).to_rfc3339(),
            "mcp_client_id": facts.mcp_client_id,
            "google_client_id": facts.google_client_id,
            "allow_api0_signin": facts.allow_api0_signin,
            // The gateway refuses to mint an OAuth code unless one of the two
            // sign-in methods is set. Precomputed so the dashboard shows the
            // same verdict the gateway will reach, rather than its own guess.
            "can_sign_in": facts.can_sign_in(),
            "member_count": facts.member_count,
            "group_count": facts.group_count,
            "endpoint_count": facts.endpoint_count,
            "mcp_tool_count": facts.mcp_tool_count,
            "api_key_count": facts.api_key_count,
            // Whether a shared downstream credential exists — never its value.
            "has_downstream_auth": facts.has_downstream_auth,
            "owners": owners,
            // 'none' when the tenant has no row at all, which is what the
            // gateway falls back to anyway.
            "auth_mode": auth_mode,
            "idp_issuer": idp_issuer,
            "idp_client_id": idp_client_id,
            "has_idp_client_secret": r.get::<_, bool>(26),
            "has_oauth_client_secret": has_oauth_secret,
            "oauth_endpoint": r.get::<_, Option<String>>(28),
            "connected_channels": r.get::<_, Vec<String>>(29),
            "per_user_scheme": r.get::<_, Option<String>>(15),
            "per_user_header": r.get::<_, Option<String>>(16),
            "per_user_verify_url": r.get::<_, Option<String>>(17),
            "has_bearer_token": has_bearer,
            "has_service_account": has_sa,
            "has_custom_headers": has_headers,
            "auth_updated_at": r
                .get::<_, Option<chrono::DateTime<chrono::Utc>>>(21)
                .map(|t| t.to_rfc3339()),
            "consumer_count": facts.consumer_count,
            // Tools that send api0's identity headers (workspace identifiers, the
            // caller's email) to a host outside `first_party_hosts`.
            "identity_leaks": tenant_leaks,
            "findings": findings,
        }));
    }

    sort_tenants(
        &mut matching,
        query.sort.as_deref().map(str::trim).unwrap_or("name"),
        query.dir.as_deref().map(str::trim),
    );
    let total = matching.len() as i64;
    let start = ((page - 1) * page_size).min(total) as usize;
    let end = (start as i64 + page_size).min(total) as usize;
    let mut tenants: Vec<serde_json::Value> = matching.drain(start..end).collect();

    // Owners, admins and members of the page's tenants. Consumers are only
    // counted: there can be thousands.
    let ids: Vec<String> = tenants
        .iter()
        .filter_map(|t| t["id"].as_str().map(str::to_string))
        .collect();
    let mut members: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    if !ids.is_empty() {
        match client
            .query(
                "SELECT tenant_id, email, role FROM tenant_users
                  WHERE tenant_id = ANY($1) AND role <> 'consumer'
                  ORDER BY role, email",
                &[&ids],
            )
            .await
        {
            Ok(rows) => {
                for r in rows {
                    members
                        .entry(r.get(0))
                        .or_default()
                        .push(serde_json::json!({"email": r.get::<_, String>(1), "role": r.get::<_, String>(2)}));
                }
            }
            Err(e) => {
                app_log!(error, error = %e, "tenants_overview: member query failed");
                return HttpResponse::InternalServerError()
                    .json(serde_json::json!({"success": false, "error": "DB error"}));
            }
        }
    }

    // Who acts through each messaging identity. A linked sender runs as this api0
    // account, so it answers "who is that Teams user here?". The external id is
    // returned for Teams only: elsewhere it is a phone number or a personal chat
    // id, which an operator does not need in order to read this row.
    let mut channel_links: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    if !ids.is_empty() {
        match client
            .query(
                "SELECT tenant_id, channel,
                        CASE WHEN channel = 'teams' THEN external_id END,
                        user_email, linked_at
                   FROM channel_identities
                  WHERE tenant_id = ANY($1)
                  ORDER BY channel, user_email",
                &[&ids],
            )
            .await
        {
            Ok(rows) => {
                for r in rows {
                    channel_links.entry(r.get(0)).or_default().push(serde_json::json!({
                        "channel": r.get::<_, String>(1),
                        "external_id": r.get::<_, Option<String>>(2),
                        "user_email": r.get::<_, String>(3),
                        "linked_at": r.get::<_, chrono::DateTime<chrono::Utc>>(4).to_rfc3339(),
                    }));
                }
            }
            Err(e) => {
                app_log!(error, error = %e, "tenants_overview: channel link query failed");
                return HttpResponse::InternalServerError()
                    .json(serde_json::json!({"success": false, "error": "DB error"}));
            }
        }
    }

    // Who each api0 account acts as downstream. The refresh token is what makes
    // a connection real; the access row is rewritten at every renewal, so it is
    // the freshest source of the name and fills in connections made before names
    // were recorded. Names only: no secret column is read.
    let mut connected: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    if !ids.is_empty() {
        match client
            .query(
                "SELECT r.tenant_id, r.user_email,
                        COALESCE(NULLIF(split_part(r.kind, '@', 2), ''), 'default'),
                        COALESCE(a.verified_identity, r.verified_identity)
                   FROM user_downstream_credentials r
                   LEFT JOIN user_downstream_credentials a
                          ON a.tenant_id = r.tenant_id
                         AND a.user_email = r.user_email
                         AND a.kind = replace(r.kind, 'oauth_refresh', 'oauth_access')
                  WHERE r.tenant_id = ANY($1)
                    AND split_part(r.kind, '@', 1) = 'oauth_refresh'
                  ORDER BY r.user_email, r.kind",
                &[&ids],
            )
            .await
        {
            Ok(rows) => {
                for r in rows {
                    connected.entry(r.get(0)).or_default().push(serde_json::json!({
                        "user_email": r.get::<_, String>(1),
                        "connection": r.get::<_, String>(2),
                        "account": r.get::<_, Option<String>>(3),
                    }));
                }
            }
            Err(e) => {
                app_log!(error, error = %e, "tenants_overview: connected account query failed");
                return HttpResponse::InternalServerError()
                    .json(serde_json::json!({"success": false, "error": "DB error"}));
            }
        }
    }

    for t in &mut tenants {
        let id = t["id"].as_str().unwrap_or_default().to_string();
        t["members"] = serde_json::Value::Array(members.remove(&id).unwrap_or_default());
        t["channel_links"] = serde_json::Value::Array(channel_links.remove(&id).unwrap_or_default());
        t["connected_accounts"] = serde_json::Value::Array(connected.remove(&id).unwrap_or_default());
    }

    app_log!(info, total = rows.len(), matching = total, "Served the tenant overview");

    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "tenants": tenants,
        "total": total,
        "page": page,
        "page_size": page_size,
        "summary": {
            "tenants": rows.len(),
            "empty": empty,
            "attention": attention,
            "risk": risk,
        },
        "first_party_hosts": own_hosts,
    }))
}

// ── Identity leaks ────────────────────────────────────────────────────────────
//
// `forward_identity` defaults to true on both tools and endpoints, which is right
// for a first-party backend and wrong for anything else: a tool pointed at Azure
// DevOps that nobody remembered to switch off sends X-Internal-Secret and the
// caller's email to Microsoft on every call. Nothing fails, so nothing notices.

/// The domains trusted with api0's identity headers, subdomains included.
///
/// `API0_FIRST_PARTY_HOSTS` is a comma-separated list. The defaults are the
/// platform's own domains; a host on the private network is always trusted
/// (see [`is_first_party`]), so internal service names need no entry.
pub(crate) fn first_party_hosts() -> Vec<String> {
    let raw = std::env::var("API0_FIRST_PARTY_HOSTS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        // api0's own domain only; a deployment adds the products it runs
        // first-party (e.g. API0_FIRST_PARTY_HOSTS=api0.ai,example.com).
        .unwrap_or_else(|| "api0.ai".to_string());
    raw.split(',')
        .map(|h| h.trim().trim_start_matches('.').to_lowercase())
        .filter(|h| !h.is_empty())
        .collect()
}

/// The host of a backend URL, lowercased, without port or credentials.
/// `None` when there is no host to speak of (relative or placeholder-only).
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://").map(|(_, r)| r).unwrap_or(url.trim());
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    let host = host.to_lowercase();
    if host.is_empty() || host.contains('{') {
        return None;
    }
    Some(host)
}

/// Whether `host` may receive api0's identity headers.
///
/// Besides the listed domains: loopback, a bare service name (no dot — only
/// resolvable inside the deployment's own network) and the RFC 1918 ranges.
pub(crate) fn is_first_party(host: &str, own: &[String]) -> bool {
    if host == "localhost" || host == "::1" || !host.contains('.') {
        return true;
    }
    if let Ok(std::net::IpAddr::V4(ip)) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback() || ip.is_private();
    }
    own.iter()
        .any(|d| host == d || host.ends_with(&format!(".{d}")))
}

/// A tool as the gateway will call it.
pub(crate) struct ToolRow {
    pub name: String,
    pub url: String,
    pub forward: bool,
    /// `None` is the MCP envelope, sent as a POST.
    pub verb: Option<String>,
    pub has_static_headers: bool,
    /// The connection the tool authenticates through; `None` is `default`.
    pub connection: Option<String>,
}

/// `(tenant, tool)` for one tenant, or every tenant with `None`.
///
/// Mirrors how the gateway assembles a tenant's tools: the active `mcp_tools`
/// rows, plus an endpoint only when no row already carries its name. Checking
/// the endpoint behind an explicit row would report a setting nobody uses.
async fn tool_rows(
    client: &deadpool_postgres::Object,
    tenant: Option<&str>,
) -> Result<Vec<(String, ToolRow)>, tokio_postgres::Error> {
    let explicit = client
        .query(
            "SELECT tenant_id, tool_name, backend_url, forward_identity, http_verb,
                    (static_headers IS NOT NULL OR static_headers_enc IS NOT NULL),
                    NULLIF(TRIM(connection_name), '')
               FROM mcp_tools
              WHERE is_active = true AND ($1::text IS NULL OR tenant_id = $1::text)",
            &[&tenant],
        )
        .await?;
    let endpoints = client
        .query(
            "SELECT g.tenant_id, g.name, e.text, e.base, g.base, e.path,
                    COALESCE(e.forward_identity, true), e.verb
               FROM api_groups g JOIN endpoints e ON g.id = e.group_id
              WHERE g.tenant_id IS NOT NULL AND ($1::text IS NULL OR g.tenant_id = $1::text)",
            &[&tenant],
        )
        .await?;

    let mut named: HashSet<(String, String)> = HashSet::new();
    let mut tools: Vec<(String, ToolRow)> = Vec::new();

    for r in &explicit {
        let tenant: String = r.get(0);
        let name: String = r.get(1);
        named.insert((tenant.clone(), name.clone()));
        tools.push((
            tenant,
            ToolRow {
                name,
                url: r.get(2),
                forward: r.get(3),
                verb: r.get(4),
                has_static_headers: r.get(5),
                connection: r.get(6),
            },
        ));
    }
    for r in &endpoints {
        let tenant: String = r.get(0);
        let group: String = r.get(1);
        let text: String = r.get(2);
        let e_base: String = r.get(3);
        let g_base: String = r.get(4);
        let path: String = r.get(5);
        let name = slugify(format!("{} {}", group, text));
        if name.is_empty() || named.contains(&(tenant.clone(), name.clone())) {
            continue;
        }
        let base = if e_base.is_empty() { &g_base } else { &e_base };
        let url = format!("{}{}", base.trim_end_matches('/'), path);
        tools.push((
            tenant,
            ToolRow { name, url, forward: r.get(6), verb: Some(r.get(7)), has_static_headers: false, connection: None },
        ));
    }
    Ok(tools)
}

/// The tools of one tenant.
pub(crate) async fn tools_of(
    client: &deadpool_postgres::Object,
    tenant: Option<&str>,
) -> Result<Vec<ToolRow>, tokio_postgres::Error> {
    Ok(tool_rows(client, tenant).await?.into_iter().map(|(_, t)| t).collect())
}

/// Per tenant, every tool that forwards identity to a host outside `own`.
async fn identity_leaks(
    client: &deadpool_postgres::Object,
    own: &[String],
) -> Result<HashMap<String, Vec<serde_json::Value>>, tokio_postgres::Error> {
    let tools = tool_rows(client, None).await?;

    let mut out: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for (tenant, ToolRow { name, url, forward, .. }) in tools {
        if !forward {
            continue;
        }
        let Some(host) = host_of(&url) else { continue };
        if is_first_party(&host, own) {
            continue;
        }
        out.entry(tenant)
            .or_default()
            .push(serde_json::json!({"tool": name, "host": host}));
    }
    for list in out.values_mut() {
        list.sort_by(|a, b| a["tool"].as_str().cmp(&b["tool"].as_str()));
    }
    Ok(out)
}

#[cfg(test)]
mod identity_leak_tests {
    use super::*;

    fn own() -> Vec<String> {
        vec!["api0.ai".to_string(), "example.com".to_string()]
    }

    fn facts() -> TenantFacts {
        TenantFacts {
            name: "Acme".into(),
            mcp_client_id: None,
            google_client_id: None,
            allow_api0_signin: false,
            has_idp: false,
            member_count: 1,
            group_count: 0,
            endpoint_count: 0,
            mcp_tool_count: 0,
            api_key_count: 0,
            consumer_count: 0,
            has_downstream_auth: false,
            untouched: false,
        }
    }

    fn names(rows: &[serde_json::Value]) -> Vec<&str> {
        rows.iter().map(|r| r["name"].as_str().unwrap()).collect()
    }

    #[test]
    fn tenants_sort_by_a_column_with_blanks_last() {
        let mut rows = vec![
            serde_json::json!({"name": "b", "mcp_client_id": null, "endpoint_count": 3}),
            serde_json::json!({"name": "a", "mcp_client_id": "zeta", "endpoint_count": 1}),
            serde_json::json!({"name": "c", "mcp_client_id": "alpha", "endpoint_count": 3}),
        ];
        sort_tenants(&mut rows, "client_id", None);
        assert_eq!(names(&rows), ["c", "a", "b"]);
        sort_tenants(&mut rows, "client_id", Some("desc"));
        assert_eq!(names(&rows), ["a", "c", "b"], "a blank client id stays last");
        // Counts go biggest first; ties keep their order.
        sort_tenants(&mut rows, "name", None);
        sort_tenants(&mut rows, "endpoints", None);
        assert_eq!(names(&rows), ["b", "c", "a"]);
        sort_tenants(&mut rows, "endpoints", Some("asc"));
        assert_eq!(names(&rows), ["a", "b", "c"]);
        // An unknown column sorts by name.
        sort_tenants(&mut rows, "'; DROP", Some("desc"));
        assert_eq!(names(&rows), ["c", "b", "a"]);
    }

    #[test]
    fn an_untouched_tenant_is_empty_and_not_flagged() {
        let t = TenantFacts { untouched: true, ..facts() };
        assert!(diagnose(&t, &[]).is_empty());
        assert!(in_view("all", &t, &[]));
        assert!(in_view("empty", &t, &[]));
        assert!(!in_view("in_use", &t, &[]));
        assert!(!in_view("whatever", &t, &[]), "unknown views fall back to in_use");
    }

    #[test]
    fn api0_sign_in_is_no_risk_on_its_own() {
        // api0 sign-in admits members and invited people only.
        let t = TenantFacts { allow_api0_signin: true, member_count: 0, ..facts() };
        assert!(!has_risk(&diagnose(&t, &[])));
    }

    #[test]
    fn a_wired_tenant_without_tools_needs_attention_but_is_no_risk() {
        let t = TenantFacts { mcp_client_id: Some("acme".into()), allow_api0_signin: false, ..facts() };
        let f = diagnose(&t, &[]);
        let texts: Vec<&str> = f.iter().filter_map(|x| x["text"].as_str()).collect();
        assert!(texts.iter().any(|x| x.starts_with("No sign-in method")));
        assert!(texts.iter().any(|x| x.starts_with("No endpoints")));
        assert!(!has_risk(&f));
        assert!(in_view("attention", &t, &f) && !in_view("risk", &t, &f));
    }

    #[test]
    fn a_tenant_with_only_its_own_identity_provider_can_sign_in() {
        let t = TenantFacts { mcp_client_id: Some("acme".into()), has_idp: true, ..facts() };
        assert!(t.can_sign_in());
        let f = diagnose(&t, &[]);
        assert!(!f.iter().any(|x| x["text"].as_str().unwrap().starts_with("No sign-in method")));
    }

    #[test]
    fn leaks_name_each_host_once() {
        let leaks: Vec<serde_json::Value> = ["a", "b", "c", "d"]
            .iter()
            .map(|t| serde_json::json!({"tool": t, "host": "dev.azure.com"}))
            .collect();
        let f = diagnose(&facts(), &leaks);
        let text = f[0]["text"].as_str().unwrap();
        assert_eq!(text.matches("dev.azure.com").count(), 1);
        assert!(text.contains("4 tools") && text.contains("a, b, c, +1 more"));
    }

    #[test]
    fn host_of_strips_scheme_port_path_and_credentials() {
        assert_eq!(host_of("https://dev.azure.com/org/_apis/wit").as_deref(), Some("dev.azure.com"));
        assert_eq!(host_of("http://user:pw@API.example.com:8443/x?y").as_deref(), Some("api.example.com"));
        assert_eq!(host_of("http://[::1]:5007/x").as_deref(), Some("::1"));
        assert_eq!(host_of("/relative/path"), None);
        assert_eq!(host_of("https://{host}/x"), None);
    }

    #[test]
    fn own_domains_and_their_subdomains_are_first_party() {
        assert!(is_first_party("example.com", &own()));
        assert!(is_first_party("api.example.com", &own()));
        assert!(!is_first_party("notexample.com", &own()));
        assert!(!is_first_party("dev.azure.com", &own()));
    }

    #[test]
    fn the_private_network_is_first_party() {
        assert!(is_first_party("localhost", &own()));
        assert!(is_first_party("backend-service", &own()));
        assert!(is_first_party("127.0.0.1", &own()));
        assert!(is_first_party("10.0.0.7", &own()));
        assert!(is_first_party("192.168.1.20", &own()));
        assert!(!is_first_party("8.8.8.8", &own()));
    }
}

#[derive(serde::Deserialize)]
pub struct UpdateTenantConfig {
    /// `None` leaves the field alone; `Some(None)` clears it. Distinguishing the
    /// two matters: a panel that edits one field must not blank the others.
    #[serde(default, deserialize_with = "double_option")]
    pub mcp_client_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub google_client_id: Option<Option<String>>,
    pub allow_api0_signin: Option<bool>,
    pub name: Option<String>,
    /// 'tenant' or 'user' (payment::tenant_billing). Absent leaves it alone.
    pub billing_mode: Option<String>,
}

pub fn double_option<'de, D>(de: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    serde::Deserialize::deserialize(de).map(Some)
}

/// PUT /api/internal/tenants/{tenant_id}/config
///
/// The admin counterpart to `set_mcp_client_id`. That one resolves its target as
/// the caller's *default* tenant, which is right for a tenant editing itself and
/// useless for an operator fixing someone else's — so this one takes the tenant
/// id explicitly and touches only the fields present in the body.
pub async fn update_tenant_config(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    body: web::Json<UpdateTenantConfig>,
) -> impl Responder {
    if !check_internal_secret(&req) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "error": "Unauthorized"}));
    }

    let tenant_id = path.into_inner();

    // A rename must produce a real name. Empty is meaningless, and an address is
    // the confusion this validation exists to stop.
    if let Some(new_name) = body.name.as_deref() {
        if !crate::endpoint_store::tenant_management::is_valid_tenant_name(new_name) {
            return HttpResponse::BadRequest().json(serde_json::json!({
                "success": false,
                "error": "A tenant name is required, and cannot be an email address"
            }));
        }
    }

    let billing_mode = match body.billing_mode.as_deref() {
        None => None,
        Some(m) => match crate::payment::tenant_billing::BillingMode::parse(m) {
            Some(mode) => Some(mode.as_str()),
            None => {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "success": false,
                    "error": "billing_mode must be 'tenant' or 'user'"
                }))
            }
        },
    };

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "update_tenant_config: no connection");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    if let Some(new_name) = body.name.as_deref() {
        match client.query_opt(NAME_TAKEN_SQL, &[&new_name, &Some(&tenant_id)]).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                return HttpResponse::Conflict()
                    .json(serde_json::json!({"success": false, "error": NAME_TAKEN}))
            }
            Err(e) => {
                app_log!(error, error = %e, "update_tenant_config: name check failed");
                return HttpResponse::InternalServerError()
                    .json(serde_json::json!({"success": false, "error": "DB error"}));
            }
        }
    }

    // Empty string means "clear it", so a blanked input does not store "".
    let blank_to_null = |v: Option<Option<String>>| -> Option<Option<String>> {
        v.map(|inner| inner.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()))
    };

    let mcp = blank_to_null(body.mcp_client_id.clone());
    let google = blank_to_null(body.google_client_id.clone());

    let result = client
        .execute(
            "UPDATE tenants
                SET mcp_client_id     = CASE WHEN $2 THEN $3 ELSE mcp_client_id END,
                    google_client_id  = CASE WHEN $4 THEN $5 ELSE google_client_id END,
                    allow_api0_signin = COALESCE($6, allow_api0_signin),
                    name              = COALESCE(NULLIF(btrim($7), ''), name),
                    billing_mode      = COALESCE($8, billing_mode)
              WHERE id = $1",
            &[
                &tenant_id,
                &mcp.is_some(),
                &mcp.clone().flatten(),
                &google.is_some(),
                &google.clone().flatten(),
                &body.allow_api0_signin,
                &body.name,
                &billing_mode,
            ],
        )
        .await
        .to_store_error();

    match result {
        Ok(0) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "No such tenant"})),
        Ok(_) => {
            app_log!(
                info,
                tenant_id = %tenant_id,
                allow_api0_signin = ?body.allow_api0_signin,
                billing_mode = ?billing_mode,
                "Admin updated tenant configuration"
            );
            HttpResponse::Ok().json(serde_json::json!({"success": true}))
        }
        Err(e) => {
            // A duplicate mcp_client_id is the caller's mistake, not a server fault:
            // the column is UNIQUE because it must resolve to exactly one tenant.
            let msg = e.to_string();
            if msg.contains(NAME_INDEX) {
                return HttpResponse::Conflict()
                    .json(serde_json::json!({"success": false, "error": NAME_TAKEN}));
            }
            if msg.contains("duplicate") || msg.contains("unique") {
                return HttpResponse::BadRequest().json(serde_json::json!({
                    "success": false,
                    "error": "That Client ID is already taken by another tenant"
                }));
            }
            app_log!(error, error = %e, tenant_id = %tenant_id, "update_tenant_config failed");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}))
        }
    }
}

#[derive(serde::Deserialize)]
pub struct DeleteTenantBody {
    /// The tenant's exact name, retyped. Deleting a tenant destroys its groups,
    /// endpoints and keys, and there is no undo — so the caller has to name the
    /// thing they mean, not just click the row they happened to have open.
    pub confirm_name: String,
}

/// The ordered statements that remove a tenant and everything under it.
///
/// Shared by the single delete and the bulk prune so the two can never disagree
/// about what "delete a tenant" means. Order matters: some children cascade,
/// `tenant_users` and `api_keys.provider_tenant_id` hold foreign keys that would
/// block, and `api_groups.tenant_id` has no foreign key at all and would be
/// orphaned silently. Every statement takes the tenant id as `$1`.
pub(crate) fn cascade_steps() -> Vec<(&'static str, String)> {
    // Endpoints of this tenant's groups, named once and reused: every child of an
    // endpoint has to go before the endpoint itself.
    const OWNED_ENDPOINTS: &str =
        "SELECT e.id FROM endpoints e JOIN api_groups g ON e.group_id = g.id
          WHERE g.tenant_id = $1";

    vec![
        // Its people had a tenant: once it is gone they must not look like
        // someone who never finished the setup (admin::setup_reminder).
        (
            "person_sources.setup_reminder_sent_at",
            "UPDATE person_sources SET setup_reminder_sent_at = NOW()
              WHERE setup_reminder_sent_at IS NULL
                AND email IN (SELECT lower(email) FROM tenant_users WHERE tenant_id = $1)"
                .to_string(),
        ),
        // Anyone defaulting to this tenant falls back to a fresh personal one.
        (
            "user_preferences.default_tenant_id",
            "UPDATE user_preferences SET default_tenant_id = NULL WHERE default_tenant_id = $1"
                .to_string(),
        ),
        (
            "parameter_alternatives",
            format!("DELETE FROM parameter_alternatives WHERE endpoint_id IN ({OWNED_ENDPOINTS})"),
        ),
        (
            "parameters",
            format!("DELETE FROM parameters WHERE endpoint_id IN ({OWNED_ENDPOINTS})"),
        ),
        (
            "user_endpoints",
            format!("DELETE FROM user_endpoints WHERE endpoint_id IN ({OWNED_ENDPOINTS})"),
        ),
        (
            "endpoints",
            "DELETE FROM endpoints WHERE group_id IN (SELECT id FROM api_groups WHERE tenant_id = $1)"
                .to_string(),
        ),
        (
            "user_groups",
            "DELETE FROM user_groups WHERE group_id IN (SELECT id FROM api_groups WHERE tenant_id = $1)"
                .to_string(),
        ),
        ("api_groups", "DELETE FROM api_groups WHERE tenant_id = $1".to_string()),
        (
            "api_keys",
            "DELETE FROM api_keys WHERE tenant_id = $1 OR provider_tenant_id = $1".to_string(),
        ),
        ("tenant_users", "DELETE FROM tenant_users WHERE tenant_id = $1".to_string()),
        // Last: takes mcp_tools, downstream auth, whatsapp channels, per-user
        // credentials and idp requests with it by cascade.
        ("tenants", "DELETE FROM tenants WHERE id = $1".to_string()),
    ]
}

/// DELETE /api/internal/tenants/{tenant_id}
///
/// Removing a tenant is not one statement. Some children cascade
/// (`mcp_tools`, `tenant_downstream_auth`, `whatsapp_channels`,
/// `user_downstream_credentials`, `idp_auth_requests`); `tenant_users` and
/// `api_keys.provider_tenant_id` hold foreign keys *without* cascade and would
/// block the delete; and `api_groups.tenant_id` has no foreign key at all, so a
/// plain delete would silently orphan its groups, endpoints and parameters.
///
/// Hence the explicit order below, in one transaction: either the tenant and
/// everything under it goes, or nothing does.
///
/// `api_usage_logs` and `credit_transactions` are deliberately left in place.
/// They are financial and audit history; losing them to a tidy-up would be worse
/// than carrying rows that point at a tenant that no longer exists.
pub async fn delete_tenant(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    body: web::Json<DeleteTenantBody>,
) -> impl Responder {
    if !check_internal_secret(&req) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "error": "Unauthorized"}));
    }

    let tenant_id = path.into_inner();

    let mut client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "delete_tenant: no connection");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    let name: String = match client
        .query_opt("SELECT name FROM tenants WHERE id = $1", &[&tenant_id])
        .await
    {
        Ok(Some(row)) => row.get(0),
        Ok(None) => {
            return HttpResponse::NotFound()
                .json(serde_json::json!({"success": false, "error": "No such tenant"}))
        }
        Err(e) => {
            app_log!(error, error = %e, "delete_tenant: lookup failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    if body.confirm_name.trim() != name.trim() {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "success": false,
            "error": "Confirmation does not match the tenant name"
        }));
    }

    let tx = match client.transaction().await {
        Ok(t) => t,
        Err(e) => {
            app_log!(error, error = %e, "delete_tenant: could not open transaction");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    let steps = cascade_steps();

    let mut removed = serde_json::Map::new();
    for (label, sql) in &steps {
        match tx.execute(sql.as_str(), &[&tenant_id]).await {
            Ok(n) => {
                removed.insert((*label).to_string(), serde_json::json!(n));
            }
            Err(e) => {
                app_log!(error, error = %e, tenant_id = %tenant_id, step = %label,
                    "delete_tenant: step failed, rolling back");
                return HttpResponse::InternalServerError().json(serde_json::json!({
                    "success": false,
                    "error": format!("Failed while clearing {}: {}", label, e)
                }));
            }
        }
    }

    if let Err(e) = tx.commit().await {
        app_log!(error, error = %e, tenant_id = %tenant_id, "delete_tenant: commit failed");
        return HttpResponse::InternalServerError()
            .json(serde_json::json!({"success": false, "error": "Commit failed"}));
    }

    app_log!(warn, tenant_id = %tenant_id, tenant_name = %name, removed = ?removed,
        "Tenant deleted by an administrator");

    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "deleted": name,
        "removed": removed,
    }))
}

#[derive(serde::Deserialize)]
pub struct AddConsumersBody {
    pub emails: Vec<String>,
}

/// POST /api/internal/tenants/{tenant_id}/consumers
///
/// Record that these people reach this tenant's tools, without giving them any
/// authority over it — the role is `consumer`, which every authorization path
/// excludes.
///
/// It exists because a provider's relationship with its users is not always
/// visible to api0. A partner whose users hold consumer API keys is linked
/// automatically at key issue; one that uses api0 only as a credit ledger — its
/// users never holding a key — leaves no trace to derive the link from. This is
/// how those get attached.
pub async fn add_consumers(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    body: web::Json<AddConsumersBody>,
) -> impl Responder {
    if !check_internal_secret(&req) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "error": "Unauthorized"}));
    }

    let tenant_id = path.into_inner();

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "add_consumers: no connection");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    match client
        .query_opt("SELECT 1 FROM tenants WHERE id = $1", &[&tenant_id])
        .await
    {
        Ok(Some(_)) => {}
        Ok(None) => {
            return HttpResponse::NotFound()
                .json(serde_json::json!({"success": false, "error": "No such tenant"}))
        }
        Err(e) => {
            app_log!(error, error = %e, "add_consumers: tenant lookup failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    }

    let mut linked: Vec<String> = Vec::new();
    let mut skipped: Vec<serde_json::Value> = Vec::new();

    for raw in &body.emails {
        let email = raw.trim().to_lowercase();
        if email.is_empty() {
            continue;
        }
        if !email.contains('@') {
            skipped.push(serde_json::json!({"email": email, "reason": "not an email address"}));
            continue;
        }

        // tenant_users.email is a foreign key into user_preferences, so someone
        // api0 has never seen cannot be linked. Say so rather than failing the
        // whole batch on one unknown address.
        let known = client
            .query_opt(
                "SELECT 1 FROM user_preferences WHERE LOWER(email) = LOWER($1)",
                &[&email],
            )
            .await;

        match known {
            Ok(Some(_)) => {}
            Ok(None) => {
                skipped.push(serde_json::json!({
                    "email": email,
                    "reason": "unknown to api0 — no account with that address"
                }));
                continue;
            }
            Err(e) => {
                skipped.push(serde_json::json!({"email": email, "reason": e.to_string()}));
                continue;
            }
        }

        match client
            .execute(
                "INSERT INTO tenant_users (tenant_id, email, role)
                 SELECT $1, up.email, 'consumer'
                   FROM user_preferences up
                  WHERE LOWER(up.email) = LOWER($2)
                 ON CONFLICT (tenant_id, email) DO NOTHING",
                &[&tenant_id, &email],
            )
            .await
        {
            Ok(_) => linked.push(email),
            Err(e) => {
                skipped.push(serde_json::json!({"email": email, "reason": e.to_string()}));
            }
        }
    }

    app_log!(
        info,
        tenant_id = %tenant_id,
        linked = linked.len(),
        skipped = skipped.len(),
        "Linked consumers to a tenant"
    );

    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "linked": linked,
        "skipped": skipped,
    }))
}

#[derive(serde::Deserialize)]
pub struct PruneBody {
    /// When true (the default), report what would go without touching anything.
    #[serde(default = "default_true")]
    pub dry_run: bool,
}

fn default_true() -> bool {
    true
}

/// Whether tenant `t` holds nothing anyone would miss, as a SQL condition. The
/// one definition of "empty": the overview counts with it and the prune deletes
/// with it, so the button never promises something else than it does.
///
/// A client id is no sign of use by itself, since every personal tenant is
/// created with a random one (`new_mcp_client_id`). One its owner chose is, and
/// so is a renamed tenant.
///
/// Never empty: a tenant with credits or any credit history (somebody may have
/// paid), one with colleagues, invites, consumers or any plan, past or present,
/// and one less than a day old, whose owner may be in the middle of the setup.
const UNTOUCHED: &str = "COALESCE(
           t.created_at < NOW() - INTERVAL '1 day'
       AND (COALESCE(btrim(t.mcp_client_id), '') = ''
            OR (t.name LIKE 'Personal — %' AND t.mcp_client_id ~ '^ws-[a-z0-9]{8}$'))
       AND t.credit_balance = 0
       AND t.first_call_at IS NULL
       AND t.google_client_id IS NULL
       AND t.idp_issuer IS NULL
       AND NOT t.allow_api0_signin
       AND t.legal_entity_id IS NULL
       AND (SELECT count(*) FROM tenant_users x WHERE x.tenant_id = t.id) <= 1
       AND NOT EXISTS (SELECT 1 FROM tenant_users x WHERE x.tenant_id = t.id AND x.role = 'consumer')
       AND NOT EXISTS (SELECT 1 FROM tenant_invites x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM api_groups x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM mcp_tools x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM api_keys x
                        WHERE x.tenant_id = t.id OR x.provider_tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM api_usage_logs x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM llm_usage x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM credit_transactions x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM tenant_downstream_auth x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM user_downstream_credentials x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM messaging_channels x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM whatsapp_channels x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM subscriptions x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM workspace_subscriptions x WHERE x.tenant_id = t.id)
       AND NOT EXISTS (SELECT 1 FROM legal_acceptances x WHERE x.tenant_id = t.id)
     , FALSE)";

fn empty_tenants_sql() -> String {
    format!("SELECT t.id, t.name, t.credit_balance FROM tenants t WHERE {UNTOUCHED} ORDER BY t.created_at ASC")
}

/// POST /api/internal/tenants/prune-empty
///
/// Removes every tenant nobody ever set up ([`UNTOUCHED`]). Defaults to a dry run: the caller sees the list
/// first and has to ask again to actually delete.
pub async fn prune_empty_tenants(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<PruneBody>,
) -> impl Responder {
    if !check_internal_secret(&req) {
        return HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "error": "Unauthorized"}));
    }

    let mut client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "prune_empty_tenants: no connection");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    let rows = match client.query(&empty_tenants_sql(), &[]).await {
        Ok(r) => r,
        Err(e) => {
            app_log!(error, error = %e, "prune_empty_tenants: query failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    let candidates: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "id": r.get::<_, String>(0),
                "name": r.get::<_, String>(1),
                "credit_balance": r.get::<_, i64>(2),
            })
        })
        .collect();

    if body.dry_run {
        return HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "dry_run": true,
            "candidates": candidates,
        }));
    }

    let ids: Vec<String> = rows.iter().map(|r| r.get::<_, String>(0)).collect();
    let steps = cascade_steps();

    // One transaction for the whole prune: a half-finished sweep would leave
    // tenants stripped of their rows but still listed.
    let tx = match client.transaction().await {
        Ok(t) => t,
        Err(e) => {
            app_log!(error, error = %e, "prune_empty_tenants: could not open transaction");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}));
        }
    };

    for id in &ids {
        for (label, sql) in &steps {
            if let Err(e) = tx.execute(sql.as_str(), &[id]).await {
                app_log!(error, error = %e, tenant_id = %id, step = %label,
                    "prune_empty_tenants: step failed, rolling back everything");
                return HttpResponse::InternalServerError().json(serde_json::json!({
                    "success": false,
                    "error": format!("Failed clearing {} for {}: {}", label, id, e)
                }));
            }
        }
    }

    if let Err(e) = tx.commit().await {
        app_log!(error, error = %e, "prune_empty_tenants: commit failed");
        return HttpResponse::InternalServerError()
            .json(serde_json::json!({"success": false, "error": "Commit failed"}));
    }

    app_log!(warn, count = ids.len(), "Pruned empty tenants");

    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "dry_run": false,
        "deleted": candidates,
    }))
}

/// Against a real database — see tenant_members::db_tests for how to run.
#[cfg(test)]
mod db_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn identity_leaks_follow_the_gateways_tool_list() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let run = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let tenant = crate::endpoint_store::tenant_management::get_or_create_personal_tenant(
            &store, &format!("leaks-{run}@example.com"),
        ).await.unwrap();
        let t = tenant.id.as_str();
        let c = store.get_admin_conn().await.unwrap();

        let g = format!("g-{run}");
        c.execute("INSERT INTO api_groups (id, name, description, base, tenant_id)
                   VALUES ($1, 'azure', '', 'https://dev.azure.com/org', $2)", &[&g, &t]).await.unwrap();
        for (id, text, fwd) in [("e1", "list items", None), ("e2", "list off", Some(false)), ("e3", "shadowed", None)] {
            c.execute("INSERT INTO endpoints (id, text, description, verb, base, path, suggested_sentence, group_id, forward_identity)
                       VALUES ($1, $2, '', 'GET', '', '/_apis/x', '', $3, $4)",
                &[&format!("{id}-{run}"), &text, &g, &fwd]).await.unwrap();
        }
        for (name, url, fwd, active) in [
            ("azure-shadowed", "https://dev.azure.com/org/x", false, true),   // explicit row wins over e3
            ("first-party", "https://api.example.com/x", true, true),
            ("internal", "http://backend-service:8080/x", true, true),
            ("jira", "https://acme.atlassian.net/rest", true, true),
            ("inactive", "https://acme.atlassian.net/rest", true, false),
        ] {
            c.execute("INSERT INTO mcp_tools (tenant_id, tool_name, backend_url, forward_identity, is_active)
                       VALUES ($1, $2, $3, $4, $5)", &[&t, &name, &url, &fwd, &active]).await.unwrap();
        }

        let own = vec!["api0.ai".to_string(), "example.com".to_string()];
        let mut leaks = identity_leaks(&c, &own).await.unwrap();
        let found: Vec<(String, String)> = leaks.remove(t).unwrap_or_default().iter()
            .map(|v| (v["tool"].as_str().unwrap().to_string(), v["host"].as_str().unwrap().to_string()))
            .collect();
        assert_eq!(found, vec![
            ("azure-list-items".to_string(), "dev.azure.com".to_string()),
            ("jira".to_string(), "acme.atlassian.net".to_string()),
        ]);
    }

    async fn has_index(c: &crate::infra::db::PgConnection) -> bool {
        c.query_one("SELECT count(*) FROM pg_indexes WHERE indexname = 'tenants_name_ci_key'", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 1
    }

    /// Existing duplicates must cost the index, never the boot.
    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL; drops and recreates a shared index"]
    async fn colliding_names_warn_instead_of_stopping_the_store() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let run = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        let c = store.get_admin_conn().await.unwrap();

        c.execute("DROP INDEX tenants_name_ci_key", &[]).await.unwrap();
        let (a, b) = (format!("dup-a-{run}"), format!("dup-b-{run}"));
        for (id, name) in [(&a, format!("Dup {run}")), (&b, format!("dup {run}"))] {
            c.execute("INSERT INTO tenants (id, name, credit_balance, created_at) VALUES ($1, $2, 0, NOW())",
                &[id, &name]).await.unwrap();
        }

        EndpointStore::new(&url).await.expect("the store still starts");
        assert!(!has_index(&c).await, "the index is skipped while names collide");

        c.execute("DELETE FROM tenants WHERE id = $1", &[&b]).await.unwrap();
        EndpointStore::new(&url).await.expect("store");
        assert!(has_index(&c).await, "and created at the next start once they don't");
        c.execute("DELETE FROM tenants WHERE id = $1", &[&a]).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn only_an_untouched_personal_tenant_is_empty() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let run = uuid::Uuid::new_v4().simple().to_string();
        let c = store.get_admin_conn().await.unwrap();
        let mut ids = std::collections::HashMap::new();
        for who in ["untouched", "today", "credits", "renamed", "chosen", "signin"] {
            let t = crate::endpoint_store::tenant_management::get_or_create_personal_tenant(
                &store, &format!("{who}-{run}@example.com"),
            ).await.unwrap();
            if who != "today" {
                c.execute("UPDATE tenants SET created_at = NOW() - INTERVAL '3 days' WHERE id = $1", &[&t.id]).await.unwrap();
            }
            ids.insert(who, t.id);
        }
        for (who, set) in [
            ("credits", "credit_balance = 5".to_string()),
            ("renamed", format!("name = 'Acme {run}'")),
            ("chosen", format!("mcp_client_id = 'acme-{run}'")),
            ("signin", "allow_api0_signin = TRUE".to_string()),
        ] {
            c.execute(&format!("UPDATE tenants SET {set} WHERE id = $1"), &[&ids[who]]).await.unwrap();
        }
        let empty: Vec<String> = c.query(&empty_tenants_sql(), &[]).await.unwrap().iter().map(|r| r.get(0)).collect();
        let found: Vec<&str> = ids.iter().filter(|(_, id)| empty.contains(id)).map(|(who, _)| *who).collect();
        assert_eq!(found, ["untouched"]);
    }
}
