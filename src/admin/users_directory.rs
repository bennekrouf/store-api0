// src/admin/users_directory.rs
//
// The super admin's directory of Mayorana's people: its customers and the
// licences they hold, and the readers signed in on its sites without one.
// Built for thousands: paged and filtered in SQL, never "load everything".
//
// Listed: an email holding a licence that is not only an api0 wallet
// (subscriptions.origin 'api0': the free allowance of a member of a workspace
// that bills each person), or an email that signed in on a Mayorana site or
// app (person_sources.seen names somewhere other than api0, or the site kept
// preferences for it in app_user_prefs), licence or not. api0 accounts and
// tenants with neither are not listed: tenants and their plans are in
// tenant_overview.rs. Neither needs an api0 account, so has_account says
// whether they also have one.
//
//   GET /api/admin/users?product=&q=&licence=&account=&sort=&page=&page_size=
//       product    mayorana | tafseel | api0, one tab each in the dashboard; a
//                  person on several is in each. api0 is every api0 account,
//                  whether or not they are otherwise listed here. Without it,
//                  everyone described above
//       q          matches the email
//       licence    live (any plan that gives access now) | paid | free | none
//       account    with | without an api0 account
//       sort       email (default) | licence | last_active | since | source
//                  (newest is since, newest first)
//       dir        asc | desc; each column has its own default
//       page       1-based; page_size up to 200
//       export=1   the whole filtered list (up to 10 000) in one page, for a CSV
//                  the dashboard builds
//   GET /api/admin/tenant-names   id, name and member count of every workspace,
//                                 for the LLM calls' workspace filter
//
// Each row still carries `workspaces`: the delete dialog names what goes with
// the person.
//
// Both need X-Internal-Secret; the gateway restricts them to the super admin.

use crate::app_log;
use crate::endpoint_store::EndpointStore;
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

const MAX_PAGE_SIZE: i64 = 200;
const MAX_EXPORT_ROWS: i64 = 10_000;

/// A licence that gives access now: the statuses payment::subscription treats
/// as live, in their paid month. A free one past its month is still live: the
/// store starts its next month on the next read.
const LIVE: &str = "s.licence IS NOT NULL AND s.status IN ('active', 'trialing') AND (s.period_end > NOW() OR s.is_free)";

/// Everyone the platform knows, one row per person: api0 accounts, licence
/// holders without one, and people only ever signed in on a site. What `up`
/// stands for in the clauses below; the strip counts over it too (platform_stats.rs).
pub(super) const PEOPLE: &str = "\
             SELECT email, default_tenant_id, created_at, TRUE AS has_account FROM user_preferences
             UNION ALL
             SELECT s.email, NULL, min(s.created_at), FALSE
               FROM subscriptions s
              WHERE s.licence IS NOT NULL
                AND s.origin IS DISTINCT FROM 'api0'
                AND NOT EXISTS (SELECT 1 FROM user_preferences a WHERE lower(a.email) = s.email)
              GROUP BY s.email
             UNION ALL
             -- Signed in on a site with neither an api0 account nor a licence.
             SELECT p.email, NULL, p.created_at, FALSE
               FROM (SELECT email, min(created_at) AS created_at FROM (
                         SELECT lower(email) AS email, created_at FROM person_sources
                         UNION ALL
                         SELECT lower(email), updated_at FROM app_user_prefs
                     ) e GROUP BY email) p
              WHERE NOT EXISTS (SELECT 1 FROM user_preferences a WHERE lower(a.email) = p.email)
                AND NOT EXISTS (SELECT 1 FROM subscriptions s
                                 WHERE s.email = p.email AND s.licence IS NOT NULL
                                   AND s.origin IS DISTINCT FROM 'api0')";

/// Whether the person is a mayorana customer: a licence that is not only an
/// api0 workspace member's wallet.
const MAYORANA: &str = "EXISTS (SELECT 1 FROM subscriptions s WHERE s.email = lower(up.email) \
                         AND s.licence IS NOT NULL AND s.origin IS DISTINCT FROM 'api0')";

/// Whether the person signed in on a Mayorana site or app (mayorana.ch,
/// tafseel.ch, …), with or without a licence: a sign-in reported somewhere
/// other than api0 (api/signup_source.rs), or preferences a site keeps for them.
const SITE_PERSON: &str = "(EXISTS (SELECT 1 FROM jsonb_object_keys(COALESCE(ps.seen, '{}'::jsonb)) k WHERE k <> 'api0') \
                           OR EXISTS (SELECT 1 FROM app_user_prefs a WHERE lower(a.email) = lower(up.email)))";

/// Whether the person signed in on Tafseel: its site, or an app of its own
/// reporting under a name that starts the same way.
const TAFSEEL: &str = "EXISTS (SELECT 1 FROM jsonb_object_keys(COALESCE(ps.seen, '{}'::jsonb)) k WHERE k LIKE 'tafseel%')";

/// Whether the person signed in on a Mayorana site or app other than Tafseel.
/// Tafseel shares mayorana.ch's Firebase project, so kept preferences alone
/// can't tell the two apart: they count here only for someone never seen on Tafseel.
const MAYORANA_SITE: &str = "EXISTS (SELECT 1 FROM jsonb_object_keys(COALESCE(ps.seen, '{}'::jsonb)) k \
                              WHERE k <> 'api0' AND k NOT LIKE 'tafseel%')";

#[derive(Debug, Deserialize)]
pub struct DirectoryQuery {
    pub product: Option<String>,
    pub q: Option<String>,
    pub licence: Option<String>,
    pub account: Option<String>,
    pub sort: Option<String>,
    pub dir: Option<String>,
    pub page: Option<i64>,
    pub page_size: Option<i64>,
    /// Set to 1 for the whole filtered list in one page (an export).
    pub export: Option<u8>,
}

/// The best live licence first: paid through Stripe, then granted by hand, then
/// free; within a kind, the dearer plan. NULL without a live licence.
const LICENCE_RANK: &str = "(SELECT max((CASE WHEN s.stripe_customer_id <> '' THEN 3 WHEN NOT s.is_free THEN 2 ELSE 1 END) * 1000000000::bigint + p.price_cents)
       FROM subscriptions s JOIN plans p ON p.id = s.plan_id
      WHERE s.email = lower(up.email) AND s.origin IS DISTINCT FROM 'api0' AND ({LIVE}))";

/// The Source column's label, as the dashboard writes it: where they came in,
/// then the tag they arrived with, else who sent them, else 'direct'. NULL when
/// nothing was recorded.
const SOURCE_LABEL: &str = "lower(CASE WHEN ps.first_source IS NULL THEN NULL ELSE
       COALESCE(ps.first_source->>'via' || ' · ', '') || COALESCE(
           NULLIF(ps.first_source->>'utm_source', ''),
           NULLIF(ps.first_source->>'ref', ''),
           NULLIF(regexp_replace(ps.first_source->>'referrer', '^[a-z]+://(www\\.)?([^/:?#]+).*$', '\\2'), ''),
           'direct') END)";

/// The ORDER BY for a sort name and direction. A whitelist: neither value is
/// ever interpolated. Rows with nothing to sort on go last either way.
fn order_by(sort: Option<&str>, dir: Option<&str>) -> String {
    // The column, and whether it sorts descending unless told otherwise.
    let (key, desc_by_default) = match sort {
        Some("licence") => (LICENCE_RANK.replace("{LIVE}", LIVE), true),
        Some("last_active") => ("last_active".to_string(), true),
        Some("since") | Some("newest") => ("up.created_at".to_string(), true),
        Some("source") => (SOURCE_LABEL.to_string(), false),
        _ => ("lower(up.email)".to_string(), false),
    };
    let desc = match dir {
        Some("asc") => false,
        Some("desc") => true,
        _ => desc_by_default,
    };
    let dir = if desc { "DESC" } else { "ASC" };
    if key == "lower(up.email)" {
        format!("{key} {dir}")
    } else {
        format!("{key} {dir} NULLS LAST, lower(up.email) ASC")
    }
}

/// The WHERE clause for a licence filter, None for an unknown one. A whitelist
/// too: the value is never interpolated.
fn licence_filter(licence: &str) -> Option<String> {
    let has = |extra: &str| {
        format!("EXISTS (SELECT 1 FROM subscriptions s WHERE s.email = lower(up.email) AND s.origin IS DISTINCT FROM 'api0' AND {LIVE}{extra})")
    };
    match licence {
        "" => Some("TRUE".into()),
        "live" => Some(has("")),
        "paid" => Some(has(" AND NOT s.is_free")),
        "free" => Some(has(" AND s.is_free")),
        "none" => Some(format!("NOT {}", has(""))),
        _ => None,
    }
}

/// The WHERE clause for whose people to list, None for an unknown product. A
/// whitelist too.
pub(super) fn product_filter(product: &str) -> Option<String> {
    match product {
        "" => Some(format!("({MAYORANA} OR {SITE_PERSON})")),
        "mayorana" => Some(format!("({MAYORANA} OR {MAYORANA_SITE} OR ({SITE_PERSON} AND NOT {TAFSEEL}))")),
        "tafseel" => Some(TAFSEEL.into()),
        "api0" => Some("up.has_account".into()),
        _ => None,
    }
}

/// The WHERE clause for an account filter, None for an unknown one. A whitelist.
fn account_filter(account: &str) -> Option<&'static str> {
    match account {
        "" => Some("TRUE"),
        "with" => Some("up.has_account"),
        "without" => Some("NOT up.has_account"),
        _ => None,
    }
}

pub async fn list_users(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<DirectoryQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let search = query.q.as_deref().map(str::trim).unwrap_or("").to_string();
    let Some(product_where) = product_filter(query.product.as_deref().map(str::trim).unwrap_or("")) else {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({"success": false, "error": "Unknown product"}));
    };
    let Some(licence_where) = licence_filter(query.licence.as_deref().map(str::trim).unwrap_or("")) else {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({"success": false, "error": "Unknown licence filter"}));
    };
    let Some(account_where) = account_filter(query.account.as_deref().map(str::trim).unwrap_or("")) else {
        return HttpResponse::BadRequest()
            .json(serde_json::json!({"success": false, "error": "Unknown account filter"}));
    };
    let export = query.export == Some(1);
    let page_size = if export {
        MAX_EXPORT_ROWS
    } else {
        query.page_size.unwrap_or(50).clamp(1, MAX_PAGE_SIZE)
    };
    let page = if export { 1 } else { query.page.unwrap_or(1).max(1) };
    let offset = (page - 1) * page_size;

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => {
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Database unavailable"}))
        }
    };

    // One row per person. The filters run in SQL so the page is all that leaves
    // the database, whatever the platform's size. Subscriptions keep emails in
    // lower case; accounts may not, hence lower(up.email) on that side.
    let sql = format!(
        "WITH people AS (
             {PEOPLE}
         )
         SELECT
             count(*) OVER () AS total,
             up.email,
             up.default_tenant_id,
             up.created_at,
             (SELECT COALESCE(json_agg(json_build_object(
                        'tenant_id', t.id, 'tenant', t.name, 'role', tu.role)
                        ORDER BY t.name), '[]'::json)
                FROM tenant_users tu JOIN tenants t ON t.id = tu.tenant_id
               WHERE tu.email = up.email) AS tenants,
             -- Every tool call, from Claude or a messaging bot, is logged with
             -- the key owner's email, and with the consumer's when a provider
             -- calls for one. api_keys.last_used is kept in case it is ever written.
             GREATEST(
                 (SELECT max(l.timestamp) FROM api_usage_logs l WHERE l.email = up.email),
                 (SELECT max(l.timestamp) FROM api_usage_logs l WHERE l.consumer_id = up.email),
                 (SELECT max(k.last_used) FROM api_keys k WHERE k.email = up.email),
                 -- The apps' AI calls, made with a licence rather than a key.
                 (SELECT max(u.created_at) FROM llm_usage u WHERE u.email = lower(up.email))
             ) AS last_active,
             up.has_account,
             -- Every Mayorana licence the email holds, live ones first; an api0
             -- wallet is not one. The licence number itself stays out: it is
             -- what unlocks the apps.
             (SELECT COALESCE(json_agg(json_build_object(
                        'id', s.id, 'plan_id', s.plan_id, 'plan', p.name, 'is_free', s.is_free,
                        'origin', s.origin,
                        'on_stripe', s.stripe_customer_id <> '',
                        'status', s.status, 'live', ({LIVE}),
                        'cancel_at_period_end', s.cancel_at_period_end,
                        'period_end', s.period_end,
                        'credits_used', s.credits_used, 'credits_granted', s.credits_granted,
                        -- While a gift lasts, the plan they still pay for.
                        'gift_paid_plan_id', s.gift_paid_plan_id,
                        'gift_paid_plan', (SELECT g.name FROM plans g WHERE g.id = s.gift_paid_plan_id))
                        ORDER BY ({LIVE}) DESC, s.is_free, s.created_at DESC), '[]'::json)
                FROM subscriptions s JOIN plans p ON p.id = s.plan_id
               WHERE s.email = lower(up.email) AND s.licence IS NOT NULL
                 AND s.origin IS DISTINCT FROM 'api0') AS licences,
             -- Where they came from and where they sign in (api/signup_source.rs).
             ps.first_source AS signup_source,
             COALESCE(ps.seen, '{{}}'::jsonb) AS seen,
             -- The apps whose AI they used, by the id each sends (X-Client-App).
             (SELECT COALESCE(json_agg(DISTINCT u.product ORDER BY u.product), '[]'::json)
                FROM llm_usage u WHERE u.email = lower(up.email) AND u.license_id IS NOT NULL) AS apps
             -- What they sign in for, by product (api/signup_source.rs).
             , COALESCE(ps.products, '{{}}'::jsonb) AS products
             , ps.country
         FROM people up
         LEFT JOIN person_sources ps ON ps.email = lower(up.email)
         WHERE {product_where}
           AND ($1 = '' OR up.email ILIKE '%' || $1 || '%')
           AND {licence_where}
           AND {account_where}
         ORDER BY {}
         LIMIT $2 OFFSET $3",
        order_by(query.sort.as_deref(), query.dir.as_deref().map(str::trim))
    );

    let rows = match client
        .query(&sql, &[&search, &page_size, &offset])
        .await
    {
        Ok(r) => r,
        Err(e) => {
            app_log!(error, error = %e, "User directory query failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Query failed"}));
        }
    };

    let total: i64 = rows.first().map(|r| r.get(0)).unwrap_or(0);
    let users: Vec<serde_json::Value> = rows
        .iter()
        .map(|r| {
            let created: Option<chrono::DateTime<chrono::Utc>> = r.get(3);
            let last: Option<chrono::DateTime<chrono::Utc>> = r.get(5);
            serde_json::json!({
                "email": r.get::<_, String>(1),
                "default_tenant_id": r.get::<_, Option<String>>(2),
                "created_at": created.map(|t| t.to_rfc3339()),
                "workspaces": r.get::<_, serde_json::Value>(4),
                "last_active": last.map(|t| t.to_rfc3339()),
                "has_account": r.get::<_, bool>(6),
                "licences": r.get::<_, serde_json::Value>(7),
                "signup_source": r.get::<_, Option<serde_json::Value>>(8),
                "seen": r.get::<_, serde_json::Value>(9),
                "apps": r.get::<_, serde_json::Value>(10),
                "products": r.get::<_, serde_json::Value>(11),
                "country": r.get::<_, Option<String>>(12),
            })
        })
        .collect();


    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "total": total,
        "page": page,
        "page_size": page_size,
        "users": users,
    }))
}

pub async fn tenant_names(req: HttpRequest, store: web::Data<Arc<EndpointStore>>) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => {
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Database unavailable"}))
        }
    };
    match client
        .query(
            "SELECT t.id, t.name, (SELECT count(*) FROM tenant_users tu WHERE tu.tenant_id = t.id)
               FROM tenants t ORDER BY lower(t.name), t.id",
            &[],
        )
        .await
    {
        Ok(rows) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "tenants": rows.iter().map(|r| serde_json::json!({
                "id": r.get::<_, String>(0),
                "name": r.get::<_, String>(1),
                "users": r.get::<_, i64>(2),
            })).collect::<Vec<_>>(),
        })),
        Err(e) => {
            app_log!(error, error = %e, "Tenant names query failed");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Query failed"}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorting_is_a_whitelist() {
        assert_eq!(order_by(Some("email; DROP TABLE x"), None), "lower(up.email) ASC");
        assert_eq!(order_by(None, Some("desc; DROP TABLE x")), "lower(up.email) ASC");
        assert!(order_by(Some("last_active"), None).starts_with("last_active DESC NULLS LAST"));
        assert!(order_by(Some("last_active"), Some("asc")).starts_with("last_active ASC NULLS LAST"));
        assert_eq!(order_by(Some("newest"), None), order_by(Some("since"), None));
        assert_eq!(order_by(None, Some("desc")), "lower(up.email) DESC");
    }

    #[test]
    fn licence_and_source_sorts_are_whole_expressions() {
        let licence = order_by(Some("licence"), None);
        assert!(licence.contains("s.status IN ('active', 'trialing')"));
        assert!(!licence.contains("{LIVE}"));
        assert!(licence.contains(") DESC NULLS LAST, lower(up.email) ASC"));
        assert!(order_by(Some("source"), Some("desc")).contains("END) DESC NULLS LAST"));
    }

    #[test]
    fn licence_filter_is_a_whitelist() {
        assert_eq!(licence_filter("").as_deref(), Some("TRUE"));
        assert!(licence_filter("paid").unwrap().contains("NOT s.is_free"));
        assert!(licence_filter("none").unwrap().starts_with("NOT EXISTS"));
        assert!(licence_filter("x' OR 1=1 --").is_none());
    }

    #[test]
    fn account_filter_is_a_whitelist() {
        assert_eq!(account_filter(""), Some("TRUE"));
        assert_eq!(account_filter("with"), Some("up.has_account"));
        assert_eq!(account_filter("without"), Some("NOT up.has_account"));
        assert!(account_filter("with' --").is_none());
    }

    #[test]
    fn product_filter_is_a_whitelist() {
        assert_eq!(product_filter("api0").as_deref(), Some("up.has_account"));
        assert_eq!(product_filter("tafseel").as_deref(), Some(TAFSEEL));
        assert!(product_filter("mayorana").unwrap().contains("k NOT LIKE 'tafseel%'"));
        assert!(product_filter("").unwrap().contains(SITE_PERSON));
        assert!(product_filter("x' OR 1=1 --").is_none());
    }

    #[test]
    fn a_site_sign_in_lists_someone_without_a_licence() {
        assert!(SITE_PERSON.contains("k <> 'api0'"), "an api0 dashboard sign-in alone is not a site's");
        assert!(SITE_PERSON.contains("app_user_prefs"));
    }

    #[test]
    fn an_api0_wallet_alone_is_not_mayorana() {
        assert!(MAYORANA.contains("origin IS DISTINCT FROM 'api0'"));
        assert!(licence_filter("free").unwrap().contains("origin IS DISTINCT FROM 'api0'"));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn each_product_lists_its_own_people() {
        use actix_web::{body::to_bytes, test::TestRequest};
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        std::env::set_var("API0_INTERNAL_SECRET", "test-secret");
        let store = Arc::new(EndpointStore::new(&url).await.expect("store"));
        let run = uuid::Uuid::new_v4().simple().to_string();
        let c = store.get_admin_conn().await.unwrap();
        // Who signed in where; `account` has only an api0 account.
        for (who, seen) in [
            ("tafseel", r#"{"tafseel.ch": "2026-01-01"}"#),
            ("mayorana", r#"{"mayorana.ch": "2026-01-01"}"#),
            ("both", r#"{"tafseel.ch": "2026-01-01", "mayorana.ch": "2026-01-01"}"#),
            ("api0", r#"{"api0": "2026-01-01"}"#),
        ] {
            let seen: serde_json::Value = serde_json::from_str(seen).unwrap();
            c.execute("INSERT INTO person_sources (email, seen) VALUES ($1, $2)", &[&format!("{who}-{run}@example.com"), &seen])
                .await
                .unwrap();
        }
        // Both sites keep preferences under the same Firebase project.
        for who in ["tafseel", "prefs"] {
            c.execute("INSERT INTO app_user_prefs (app, email) VALUES ('site', $1)", &[&format!("{who}-{run}@example.com")])
                .await
                .unwrap();
        }
        for who in ["api0", "account"] {
            c.execute("INSERT INTO user_preferences (email, hidden_defaults) VALUES ($1, '')", &[&format!("{who}-{run}@example.com")])
                .await
                .unwrap();
        }
        for (product, expected) in [
            ("tafseel", vec!["both", "tafseel"]),
            ("mayorana", vec!["both", "mayorana", "prefs"]),
            ("api0", vec!["account", "api0"]),
            ("", vec!["both", "mayorana", "prefs", "tafseel"]),
        ] {
            let req = TestRequest::default().insert_header(("X-Internal-Secret", "test-secret")).to_http_request();
            let query = web::Query::from_query(&format!("product={product}&q={run}")).unwrap();
            let res = list_users(req.clone(), web::Data::new(store.clone()), query).await.respond_to(&req);
            assert_eq!(res.status(), 200, "{product}");
            let body = to_bytes(res.map_into_boxed_body().into_body()).await.ok().unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let listed: Vec<&str> =
                body["users"].as_array().unwrap().iter().map(|u| u["email"].as_str().unwrap().split('-').next().unwrap()).collect();
            assert_eq!(listed, expected, "{product}");
        }
    }
}
