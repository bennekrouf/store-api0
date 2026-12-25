// src/api/signup_source.rs
//
// Where a person came from, and where they sign in. Behind X-Internal-Secret
// (gateway-proxied).
//
//   PUT /user/signup-source — { email, via, country?, source?: { referrer, landing, utm_source, product, … } }
//
// Every front-end reports a sign-in under its own `via`: the api0 dashboard,
// a site that signs people in through the gateway, a desktop app asking for
// its licence, a partner service with a store key (record, called from the
// licence route). Each report moves person_sources.seen[via] to now, and
// when it names a product, person_sources.products[product]. The first
// report for a person new that day also becomes their first_source, with the
// referrer and tags that front-end saw on their first landing. Only then, and
// only once: a returning user who arrives from a newsletter link has not
// "signed up" from it, and the first touch is the one that brought them.
//
// `country` is the gateway's lookup of where the report came from: the latest
// known one is kept, as a two-letter code and never an address.

use crate::app_log;
use crate::endpoint_store::EndpointStore;
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::sync::Arc;
use deadpool_postgres::GenericClient;

/// The fields kept, and nothing else: the browser sends whatever it likes.
const FIELDS: &[&str] = &[
    "referrer",
    "landing",
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_term",
    "utm_content",
    "ref",
    // What they signed in for, from a site that knows: the product whose page,
    // panel or download asked, the page it started on, and 'download' or
    // 'sign-in'.
    "product",
    "page",
    "action",
];

/// A URL or a tag, not an essay.
const MAX_LEN: usize = 300;
/// A front-end's name is a short id.
const MAX_VIA_LEN: usize = 40;

#[derive(Debug, Deserialize)]
pub struct SignupSourceRequest {
    pub email: String,
    /// Which front-end the person signed in on. Older dashboards send none.
    #[serde(default)]
    pub via: Option<String>,
    #[serde(default)]
    pub source: Value,
    #[serde(default)]
    pub country: Option<String>,
}

/// The kept fields of `source`, trimmed and cut to length; `None` when nothing
/// is left to record.
pub fn clean_source(source: &Value) -> Option<Value> {
    let obj = source.as_object()?;
    let mut kept = Map::new();
    for field in FIELDS {
        if let Some(value) = obj.get(*field).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                kept.insert(field.to_string(), Value::String(value.chars().take(MAX_LEN).collect()));
            }
        }
    }
    (!kept.is_empty()).then_some(Value::Object(kept))
}

/// A front-end's name as a key: lower case, letters, digits and `.-_` only.
/// `None` when nothing usable is left.
pub fn clean_via(via: &str) -> Option<String> {
    let cleaned: String = via
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' })
        .take(MAX_VIA_LEN)
        .collect();
    let cleaned = cleaned.trim_matches('-').to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// A two-letter country code in upper case; `None` for anything else, so
/// nothing longer (an address, say) is ever kept.
pub fn clean_country(country: &str) -> Option<String> {
    let code = country.trim();
    (code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic())).then(|| code.to_ascii_uppercase())
}

/// The first_source a report would write: its tags, plus where it came in.
fn first_source(via: &str, source: Option<Value>) -> Value {
    let mut first = match source {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    first.insert("via".into(), Value::String(via.to_string()));
    Value::Object(first)
}

/// The product a sign-in was for, and the action that asked ('download' or
/// 'sign-in'), when the front-end said.
fn product_of(source: Option<&Value>) -> (Option<String>, Option<String>) {
    let field = |k: &str| source.and_then(|s| s.get(k)).and_then(Value::as_str).map(str::to_string);
    let product = field("product").and_then(|p| clean_via(&p));
    let action = product.as_ref().map(|_| field("action").and_then(|a| clean_via(&a)).unwrap_or_else(|| "sign-in".into()));
    (product, action)
}

/// Record that `email` signed in on `via`, what for if the front-end said
/// (products, new or returning), and where they came from if they are new. Returns whether this report became their first_source.
pub async fn record<C: GenericClient>(
    client: &C,
    email: &str,
    via: &str,
    source: Option<Value>,
    country: Option<&str>,
) -> Result<bool, tokio_postgres::Error> {
    let email = email.trim().to_lowercase();
    // New: nothing about them, account or licence, is older than a day. A day
    // covers the gap between creating the account and the first report.
    let new: bool = client
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM subscriptions
                                 WHERE email = $1 AND created_at < NOW() - INTERVAL '1 day')
                AND NOT EXISTS (SELECT 1 FROM user_preferences
                                 WHERE lower(email) = $1 AND created_at < NOW() - INTERVAL '1 day')",
            &[&email],
        )
        .await?
        .get(0);
    // What this sign-in was for, new or returning: kept per product.
    let (product, action) = product_of(source.as_ref());
    let first = new.then(|| first_source(via, source));
    // An unknown country leaves the one already known.
    let country = country.and_then(clean_country);
    let row = client
        .query_one(
            "INSERT INTO person_sources AS ps (email, first_source, seen, products, country)
             VALUES ($1, $2, jsonb_build_object($3::text, NOW()),
                     CASE WHEN $4::text IS NULL THEN '{}'::jsonb
                          ELSE jsonb_build_object($4::text, jsonb_build_object(
                                 'first_at', NOW(), 'last_at', NOW(), 'count', 1,
                                 'via', $3::text, 'action', $5::text)) END,
                     $6)
             ON CONFLICT (email) DO UPDATE
                SET seen = ps.seen || jsonb_build_object($3::text, NOW()),
                    first_source = COALESCE(ps.first_source, EXCLUDED.first_source),
                    country = COALESCE(EXCLUDED.country, ps.country),
                    products = CASE WHEN $4::text IS NULL THEN ps.products
                                    ELSE ps.products || jsonb_build_object($4::text, jsonb_build_object(
                                           'first_at', COALESCE(ps.products->$4::text->'first_at', to_jsonb(NOW())),
                                           'last_at', NOW(),
                                           'count', COALESCE((ps.products->$4::text->>'count')::int, 0) + 1,
                                           'via', $3::text, 'action', $5::text)) END
             RETURNING first_source IS NOT NULL AND first_source = $2",
            &[&email, &first, &via, &product, &action, &country],
        )
        .await?;
    // NULL when nothing was offered ($2 NULL).
    Ok(row.get::<_, Option<bool>>(0).unwrap_or(false))
}

/// `record`, from a route whose answer does not depend on it: a failure is
/// only logged.
pub async fn record_quietly(store: &EndpointStore, email: &str, via: &str, country: Option<&str>) {
    let result = match store.get_admin_conn().await {
        Ok(client) => record(&client, email, via, None, country).await.map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = result {
        app_log!(error, error = %e, email = %email, via = %via, "Sign-in source not recorded");
    }
}

pub async fn set_signup_source_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SignupSourceRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    // The gateway names api0's own sign-ins; a dashboard from before `via`
    // sends none, and is api0's.
    let Some(via) = clean_via(body.via.as_deref().unwrap_or("api0")) else {
        return HttpResponse::BadRequest().json(serde_json::json!({ "success": false, "error": "Unknown front-end" }));
    };
    let source = clean_source(&body.source);

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => {
            app_log!(error, error = %e, "Signup source: no database connection");
            return HttpResponse::InternalServerError().json(serde_json::json!({ "success": false }));
        }
    };
    match record(&client, &body.email, &via, source, body.country.as_deref()).await {
        Ok(first) => {
            if first {
                app_log!(info, email = %body.email, via = %via, "Signup source recorded");
            }
            HttpResponse::Ok().json(serde_json::json!({ "success": true, "recorded": first }))
        }
        Err(e) => {
            app_log!(error, error = %e, email = %body.email, "Signup source not recorded");
            HttpResponse::InternalServerError().json(serde_json::json!({ "success": false }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn keeps_only_known_fields_trimmed_and_cut() {
        let long = "x".repeat(MAX_LEN + 50);
        let cleaned = clean_source(&json!({
            "referrer": "  https://www.reddit.com/r/mcp  ",
            "utm_source": long,
            "password": "nope",
            "utm_medium": "",
        }))
        .unwrap();
        assert_eq!(cleaned["referrer"], "https://www.reddit.com/r/mcp");
        assert_eq!(cleaned["utm_source"].as_str().unwrap().len(), MAX_LEN);
        assert!(cleaned.get("password").is_none());
        assert!(cleaned.get("utm_medium").is_none());
    }

    #[test]
    fn keeps_what_they_signed_in_for() {
        let cleaned = clean_source(&json!({
            "product": "ais-monitor", "action": "download", "page": "/fr/apps/ais-monitor",
        }))
        .unwrap();
        assert_eq!(cleaned, json!({ "product": "ais-monitor", "action": "download", "page": "/fr/apps/ais-monitor" }));
    }

    #[test]
    fn product_is_a_key_and_action_defaults() {
        let src = json!({ "product": " AIS-Monitor ", "page": "/apps/ais-monitor" });
        assert_eq!(product_of(Some(&src)), (Some("ais-monitor".into()), Some("sign-in".into())));
        let src = json!({ "product": "ais-runner", "action": "download" });
        assert_eq!(product_of(Some(&src)), (Some("ais-runner".into()), Some("download".into())));
        assert_eq!(product_of(Some(&json!({ "action": "download" }))), (None, None));
        assert_eq!(product_of(None), (None, None));
    }

    #[test]
    fn nothing_to_record_is_none() {
        assert!(clean_source(&json!({})).is_none());
        assert!(clean_source(&json!({ "referrer": "  " })).is_none());
        assert!(clean_source(&json!("https://x.com")).is_none());
        assert!(clean_source(&Value::Null).is_none());
    }

    #[test]
    fn country_is_a_two_letter_code_or_nothing() {
        assert_eq!(clean_country(" cn ").as_deref(), Some("CN"));
        for not in ["", "China", "1.2.3.4", "C1", "é"] {
            assert_eq!(clean_country(not), None, "{not}");
        }
    }

    #[test]
    fn via_is_a_short_key() {
        assert_eq!(clean_via(" Mayorana.CH ").as_deref(), Some("mayorana.ch"));
        assert_eq!(clean_via("git agent/2").as_deref(), Some("git-agent-2"));
        assert_eq!(clean_via(&"a".repeat(80)).unwrap().len(), MAX_VIA_LEN);
        assert!(clean_via("  ").is_none());
        assert!(clean_via("///").is_none());
    }

    #[test]
    fn first_source_names_where_it_came_in() {
        assert_eq!(first_source("api0", None), json!({ "via": "api0" }));
        assert_eq!(
            first_source("site", Some(json!({ "utm_source": "reddit", "via": "spoofed" }))),
            json!({ "utm_source": "reddit", "via": "site" })
        );
    }
}
