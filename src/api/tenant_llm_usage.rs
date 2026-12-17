// src/api/tenant_llm_usage.rs
//
// What a workspace's AI use came to, for its own owners and admins: tokens in
// and out, credits and calls, in total and per person. The platform-wide
// ledger (admin/llm_calls.rs, admin/platform_stats.rs) is the super admin's and
// names the model; this one never does. It reads the same two tables and
// returns only people, tokens, credits, calls and the period — no provider, no
// model, no region, no task.
//
//   GET /api/user/tenant/usage?email=&tz=Europe/Zurich
//   → { success, tenant: {id, name}, tz, periods: [{ period: today | 7d | year,
//       since, calls, failed, input_tokens, output_tokens, credits, users }] }
//
//   GET /api/user/tenant/usage/users?email=&period=today|7d|year&tz=
//   → { success, tenant, period, since, users: [{ user, calls, input_tokens,
//       output_tokens, credits }] }, the heaviest first
//
// The workspace is the caller's active one (get_default_tenant), never a
// parameter, and only an owner or admin of it may read. Calls of api0's own
// (YAML and reference-data imports, no licence, no credits) are not the
// workspace's and are left out; a licence call and a bot turn are in.
//
// Needs X-Internal-Secret; the gateway binds `email` to the verified caller.

use crate::app_log;
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::tenant_management::{get_default_tenant, is_no_workspace};
use crate::endpoint_store::{EndpointStore, StoreError};
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

const PERIODS: &[&str] = &["today", "7d", "year"];

/// Members who may read the workspace's usage.
pub fn may_view_usage(role: &str) -> bool {
    matches!(role, "owner" | "admin")
}

#[derive(Debug, Deserialize)]
pub struct UsageQuery {
    pub email: String,
    pub tz: Option<String>,
    pub period: Option<String>,
}

/// An IANA zone name shaped like one, else None (Postgres has the last word).
fn zone(tz: Option<&str>) -> Option<String> {
    let tz = tz?.trim();
    let shaped = !tz.is_empty()
        && tz.len() <= 64
        && tz.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '+' | '-'));
    shaped.then(|| tz.to_string())
}

// $1 zone, $2 workspace. The same rows as the platform ledger, cut to the
// workspace and to this year (or the last 7 days, early in January).
const CALLS_CTE: &str = "
    WITH b AS (
        SELECT date_trunc('day', NOW() AT TIME ZONE $1) AT TIME ZONE $1 AS day0,
               NOW() - INTERVAL '7 days' AS week0,
               date_trunc('year', NOW() AT TIME ZONE $1) AT TIME ZONE $1 AS year0
    ),
    calls AS (
        SELECT u.created_at AS at, u.email, u.input_tokens, u.output_tokens, u.credits,
               u.status_code AS status, 1 AS calls
          FROM llm_usage u, b
         WHERE u.tenant_id = $2 AND u.license_id IS NOT NULL
           AND u.created_at >= LEAST(b.day0, b.week0, b.year0)
        UNION ALL
        SELECT l.timestamp, l.email,
               COALESCE(l.input_tokens, 0), COALESCE(l.output_tokens, 0), NULL::BIGINT,
               COALESCE(l.response_status, 0), COALESCE((l.metadata->>'llm_calls')::INT, 1)
          FROM api_usage_logs l, b
         WHERE l.method = 'LLM' AND l.tenant_id = $2
           AND l.timestamp >= LEAST(b.day0, b.week0, b.year0)
    ),
    periods AS (
        SELECT 'today' AS period, 1 AS ord, day0 AS since FROM b
        UNION ALL SELECT '7d', 2, week0 FROM b
        UNION ALL SELECT 'year', 3, year0 FROM b
    )";

const TOTALS_SQL: &str = "
    SELECT p.period, p.since,
           COALESCE(sum(c.calls), 0)::BIGINT,
           count(c.at) FILTER (WHERE c.status NOT BETWEEN 200 AND 299),
           COALESCE(sum(c.input_tokens), 0)::BIGINT,
           COALESCE(sum(c.output_tokens), 0)::BIGINT,
           COALESCE(sum(c.credits), 0)::BIGINT,
           count(DISTINCT c.email) FILTER (WHERE c.email <> '')
      FROM periods p
      LEFT JOIN calls c ON c.at >= p.since
     GROUP BY p.period, p.ord, p.since
     ORDER BY p.ord";

// $3 is the period asked for.
const USERS_SQL: &str = "
    SELECT p.since, c.email,
           COALESCE(sum(c.calls), 0)::BIGINT,
           COALESCE(sum(c.input_tokens), 0)::BIGINT,
           COALESCE(sum(c.output_tokens), 0)::BIGINT,
           COALESCE(sum(c.credits), 0)::BIGINT
      FROM periods p
      JOIN calls c ON c.at >= p.since
     WHERE p.period = $3
     GROUP BY p.since, c.email
     ORDER BY 4 + 5 DESC, c.email";

struct Seat {
    id: String,
    name: String,
}

enum Denied {
    Forbidden(String),
    NoWorkspace,
    Store(StoreError),
}

/// The caller's active workspace, if they own or administer it.
async fn seat(store: &EndpointStore, email: &str) -> Result<Seat, Denied> {
    let tenant = match get_default_tenant(store, email).await {
        Ok(t) => t,
        Err(e) if is_no_workspace(&e) => return Err(Denied::NoWorkspace),
        Err(e) => return Err(Denied::Store(e)),
    };
    let client = store.get_admin_conn().await.map_err(Denied::Store)?;
    let row = client
        .query_opt(
            "SELECT role FROM tenant_users WHERE tenant_id = $1 AND LOWER(email) = LOWER($2)",
            &[&tenant.id, &email],
        )
        .await
        .to_store_error()
        .map_err(Denied::Store)?;
    match row {
        Some(r) if may_view_usage(&r.get::<_, String>(0)) => Ok(Seat { id: tenant.id, name: tenant.name }),
        Some(_) => Err(Denied::Forbidden("Only a workspace owner or admin can see its usage".into())),
        None => Err(Denied::Forbidden("You are not a member of this workspace".into())),
    }
}

fn denied(d: Denied) -> HttpResponse {
    match d {
        Denied::Forbidden(m) => HttpResponse::Forbidden().json(serde_json::json!({"success": false, "message": m})),
        Denied::NoWorkspace => HttpResponse::Ok()
            .json(serde_json::json!({"success": true, "no_workspace": true, "periods": [], "users": []})),
        Denied::Store(e) => {
            app_log!(error, error = %e, "Workspace usage: could not resolve the caller");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "message": "Could not read the usage"}))
        }
    }
}

/// Run `sql` for the workspace, counting in UTC when the zone is unknown.
async fn query(
    store: &EndpointStore,
    sql: &str,
    tz: Option<&str>,
    tenant_id: &str,
    period: Option<&str>,
) -> Result<(String, Vec<tokio_postgres::Row>), HttpResponse> {
    let client = store.get_admin_conn().await.map_err(|_| {
        HttpResponse::InternalServerError().json(serde_json::json!({"success": false, "message": "Database unavailable"}))
    })?;
    let full = format!("{}{}", CALLS_CTE, sql);
    let run = |tz: String| {
        let client = &client;
        let full = full.clone();
        let tenant = tenant_id.to_string();
        let period = period.map(str::to_string);
        async move {
            match period {
                Some(p) => client.query(full.as_str(), &[&tz, &tenant, &p]).await,
                None => client.query(full.as_str(), &[&tz, &tenant]).await,
            }
        }
    };
    let mut tz = zone(tz).unwrap_or_else(|| "UTC".to_string());
    let mut result = run(tz.clone()).await;
    if result.is_err() && tz != "UTC" {
        tz = "UTC".to_string();
        result = run(tz.clone()).await;
    }
    match result {
        Ok(rows) => Ok((tz, rows)),
        Err(e) => {
            app_log!(error, error = %e, "Workspace usage query failed");
            Err(HttpResponse::InternalServerError().json(serde_json::json!({"success": false, "message": "Query failed"})))
        }
    }
}

pub async fn tenant_usage(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    q: web::Query<UsageQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let seat = match seat(&store, &q.email).await {
        Ok(s) => s,
        Err(d) => return denied(d),
    };
    let (tz, rows) = match query(&store, TOTALS_SQL, q.tz.as_deref(), &seat.id, None).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let periods: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let since: chrono::DateTime<chrono::Utc> = r.get(1);
            serde_json::json!({
                "period": r.get::<_, String>(0),
                "since": since.to_rfc3339(),
                "calls": r.get::<_, i64>(2),
                "failed": r.get::<_, i64>(3),
                "input_tokens": r.get::<_, i64>(4),
                "output_tokens": r.get::<_, i64>(5),
                "credits": r.get::<_, i64>(6),
                "users": r.get::<_, i64>(7),
            })
        })
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "tenant": { "id": seat.id, "name": seat.name },
        "tz": tz,
        "periods": periods,
    }))
}

pub async fn tenant_usage_users(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    q: web::Query<UsageQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let period = q.period.as_deref().map(str::trim).filter(|p| !p.is_empty()).unwrap_or("7d");
    if !PERIODS.contains(&period) {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({"success": false, "message": format!("Unknown period '{}'", period)}));
    }
    let seat = match seat(&store, &q.email).await {
        Ok(s) => s,
        Err(d) => return denied(d),
    };
    let (tz, rows) = match query(&store, USERS_SQL, q.tz.as_deref(), &seat.id, Some(period)).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let since = rows.first().map(|r| r.get::<_, chrono::DateTime<chrono::Utc>>(0).to_rfc3339());
    let users: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            serde_json::json!({
                "user": r.get::<_, String>(1),
                "calls": r.get::<_, i64>(2),
                "input_tokens": r.get::<_, i64>(3),
                "output_tokens": r.get::<_, i64>(4),
                "credits": r.get::<_, i64>(5),
            })
        })
        .collect();
    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "tenant": { "id": seat.id, "name": seat.name },
        "tz": tz,
        "period": period,
        "since": since,
        "users": users,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_owners_and_admins_may_read() {
        assert!(may_view_usage("owner"));
        assert!(may_view_usage("admin"));
        for role in ["member", "viewer", "consumer", "", "Owner"] {
            assert!(!may_view_usage(role), "{role}");
        }
    }

    #[test]
    fn the_queries_scope_to_the_workspace_and_name_no_model() {
        for sql in [CALLS_CTE, TOTALS_SQL, USERS_SQL] {
            for banned in ["model", "provider", "region", "task"] {
                assert!(!sql.to_lowercase().contains(banned), "{banned} in query");
            }
        }
        assert!(CALLS_CTE.matches("tenant_id = $2").count() == 2, "both tables are filtered by workspace");
    }

    #[test]
    fn zone_accepts_iana_names_only() {
        assert_eq!(zone(Some("Europe/Zurich")).as_deref(), Some("Europe/Zurich"));
        assert_eq!(zone(Some("UTC'; DROP TABLE x")), None);
    }
}
