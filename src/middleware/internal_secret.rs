// src/middleware/internal_secret.rs
//
// The store sits behind the gateway and has no user authentication of its own.
// Routes that read or write a tenant's credentials must therefore prove the
// caller is the gateway, not a browser that happened to find the port.
//
// Returns `Some(401)` to short-circuit the handler, `None` to continue:
//
//     if let Some(deny) = require_internal_secret(&req) { return deny; }
//
// An unset or empty `API0_INTERNAL_SECRET` denies everything rather than
// allowing it. A misconfigured deployment should fail closed and loudly.

use crate::app_log;
use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::middleware::Next;
use actix_web::{HttpRequest, HttpResponse};

// ── The guard on every route ──────────────────────────────────────────────────
//
// The checks inside handlers came one route at a time, and most routes never
// got one: a request that reached the port could read a tenant's stored
// credentials, mint keys for any email, or make anyone a super admin. So the
// whole `/api` scope sits behind one guard, and a route is open only by being
// named below.
//
// What gets through:
//   - X-Internal-Secret, on any route: the gateway and the bridge;
//   - X-Service-Key, on the routes whose handler checks the key's scope
//     (middleware/service_key.rs): first-party apps that spend credits or
//     send mail;
//   - nothing, on PUBLIC_ROUTES: the health check, and the name of the AI
//     model the uploader uses.

/// Open to anyone. Neither returns anything but a status or a model's name.
const PUBLIC_ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/health"),
    ("GET", "/api/system/ai-config"),
];

/// Routes whose handler calls `service_key::require_scope`. A service key is
/// let through here and checked there; on any other route it counts for nothing.
const SERVICE_KEY_ROUTES: &[(&str, &str)] = &[
    ("GET", "/api/user/credits/{}"),
    ("POST", "/api/user/credits"),
    ("POST", "/api/user/credits/spend"),
    ("GET", "/api/plans/usage/{}"),
    ("POST", "/api/plans/free"),
    ("POST", "/api/internal/email/send"),
];

/// Whether `path` matches `pattern`, where `{}` is any one non-empty segment.
fn matches(pattern: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    let mut pat = pattern.split('/');
    let mut got = path.split('/');
    loop {
        match (pat.next(), got.next()) {
            (None, None) => return true,
            (Some("{}"), Some(seg)) if !seg.is_empty() => {}
            (Some(p), Some(seg)) if p == seg => {}
            _ => return false,
        }
    }
}

fn listed(list: &[(&str, &str)], method: &str, path: &str) -> bool {
    list.iter().any(|(m, p)| *m == method && matches(p, path))
}

/// What the guard decides, apart from the request so tests need no server.
fn admits(method: &str, path: &str, secret_ok: bool, has_service_key: bool) -> bool {
    secret_ok
        || listed(PUBLIC_ROUTES, method, path)
        || (has_service_key && listed(SERVICE_KEY_ROUTES, method, path))
}

/// The guard, for `middleware::from_fn` on the `/api` scope.
pub async fn guard(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    let expected = std::env::var("API0_INTERNAL_SECRET").ok();
    let presented = req.headers().get("X-Internal-Secret").and_then(|v| v.to_str().ok());
    let secret_ok = is_authorised(expected.as_deref(), presented);
    let has_service_key = req.headers().contains_key(crate::middleware::service_key::SERVICE_KEY_HEADER);

    if admits(req.method().as_str(), req.path(), secret_ok, has_service_key) {
        return next.call(req).await.map(ServiceResponse::map_into_left_body);
    }

    if expected.as_deref().unwrap_or_default().is_empty() {
        app_log!(error, "API0_INTERNAL_SECRET is unset — denying every store request");
    } else {
        app_log!(warn, method = %req.method(), path = %req.path(), "Refused a store request without the internal secret");
    }
    Ok(req.into_response(unauthorized()).map_into_right_body())
}

pub fn require_internal_secret(req: &HttpRequest) -> Option<HttpResponse> {
    let expected = std::env::var("API0_INTERNAL_SECRET").ok();
    let presented = req
        .headers()
        .get("X-Internal-Secret")
        .and_then(|v| v.to_str().ok());

    if is_authorised(expected.as_deref(), presented) {
        return None;
    }

    if expected.as_deref().unwrap_or_default().is_empty() {
        app_log!(error, "API0_INTERNAL_SECRET is unset — denying an internal request");
    } else {
        app_log!(
            warn,
            path = %req.path(),
            "Rejected a request to an internal route without the shared secret"
        );
    }
    Some(unauthorized())
}

/// The decision, separated from the request so it can be tested without
/// mutating process-wide environment state from a parallel test run.
fn is_authorised(expected: Option<&str>, presented: Option<&str>) -> bool {
    match (expected, presented) {
        // Fail closed: no configured secret means nothing is authorised, rather
        // than everything being authorised against the empty string.
        (None, _) | (Some(""), _) => false,
        (Some(expected), Some(presented)) => same_bytes(expected.as_bytes(), presented.as_bytes()),
        (Some(_), None) => false,
    }
}

/// Equal, compared in time that depends only on the length, so a guess cannot
/// be refined by timing how soon it is refused.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn unauthorized() -> HttpResponse {
    HttpResponse::Unauthorized().json(serde_json::json!({
        "success": false,
        "error": "Unauthorized"
    }))
}

#[cfg(test)]
mod guard_tests {
    use super::{admits, matches};

    #[test]
    fn every_route_needs_the_secret_unless_it_is_named() {
        assert!(!admits("GET", "/api/user/downstream-credentials", false, false));
        assert!(!admits("PUT", "/api/internal/user-role", false, false));
        assert!(!admits("POST", "/api/key/generate", false, false));
        assert!(!admits("GET", "/api/groups/ana@example.com", false, false));
        assert!(admits("GET", "/api/groups/ana@example.com", true, false));
    }

    #[test]
    fn the_health_check_and_the_model_name_are_open() {
        assert!(admits("GET", "/api/health", false, false));
        assert!(admits("GET", "/api/system/ai-config", false, false));
        assert!(!admits("POST", "/api/health", false, false));
    }

    #[test]
    fn a_service_key_opens_only_the_routes_that_check_it() {
        assert!(admits("GET", "/api/user/credits/t-1", false, true));
        assert!(admits("POST", "/api/user/credits/spend", false, true));
        assert!(admits("POST", "/api/internal/email/send", false, true));
        assert!(!admits("GET", "/api/user/credit-transactions/t-1", false, true));
        assert!(!admits("GET", "/api/user/credits/t-1", false, false));
        assert!(!admits("PUT", "/api/internal/user-role", false, true));
    }

    /// Wired into an app as http_server.rs does: a refused request never
    /// reaches its handler, a named one does.
    #[actix_web::test]
    async fn the_guard_stops_requests_before_the_handler() {
        use actix_web::{test, web, App, HttpResponse};
        let app = test::init_service(
            App::new().service(
                web::scope("/api")
                    .wrap(actix_web::middleware::from_fn(super::guard))
                    .route("/health", web::get().to(|| async { HttpResponse::Ok().finish() }))
                    .route("/user/credits", web::post().to(|| async { HttpResponse::Ok().finish() }))
                    .route("/internal/user-role", web::put().to(|| async { HttpResponse::Ok().finish() })),
            ),
        )
        .await;

        let call = |req: test::TestRequest| {
            let app = &app;
            async move { test::call_service(app, req.to_request()).await.status().as_u16() }
        };
        assert_eq!(call(test::TestRequest::put().uri("/api/internal/user-role")).await, 401);
        assert_eq!(
            call(test::TestRequest::put().uri("/api/internal/user-role").insert_header(("X-Internal-Secret", "guess"))).await,
            401
        );
        assert_eq!(
            call(test::TestRequest::put().uri("/api/internal/user-role").insert_header(("X-Service-Key", "k"))).await,
            401
        );
        assert_eq!(call(test::TestRequest::get().uri("/api/health")).await, 200);
        // Let through to the handler, which checks the key's scope itself.
        assert_eq!(
            call(test::TestRequest::post().uri("/api/user/credits").insert_header(("X-Service-Key", "k"))).await,
            200
        );
    }

    #[test]
    fn a_wildcard_is_one_whole_segment() {
        assert!(matches("/api/user/credits/{}", "/api/user/credits/abc"));
        assert!(matches("/api/user/credits/{}", "/api/user/credits/abc/"));
        assert!(!matches("/api/user/credits/{}", "/api/user/credits/"));
        assert!(!matches("/api/user/credits/{}", "/api/user/credits/a/b"));
        assert!(!matches("/api/user/credits", "/api/user/credits/spend"));
    }
}

#[cfg(test)]
mod tests {
    use super::is_authorised;

    #[test]
    fn the_matching_secret_is_allowed() {
        assert!(is_authorised(Some("s3cret"), Some("s3cret")));
    }

    #[test]
    fn a_wrong_or_absent_header_is_denied() {
        assert!(!is_authorised(Some("s3cret"), Some("guess")));
        assert!(!is_authorised(Some("s3cret"), None));
    }

    #[test]
    fn an_unset_secret_denies_everything() {
        // The dangerous shape: a deployment that forgot the variable must not
        // become one where every caller matches the empty string.
        assert!(!is_authorised(None, None));
        assert!(!is_authorised(None, Some("")));
        assert!(!is_authorised(Some(""), Some("")));
    }
}
