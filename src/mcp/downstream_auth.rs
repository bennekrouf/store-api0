// src/downstream_auth_handler.rs
// HTTP handlers for GET/PUT/DELETE /api/user/downstream-auth
// and GET /api/tenant/downstream-auth/{tenant_id} (internal, used by gateway)
//
// Every route takes an optional `connection` (query string, or body field on
// PUT) naming one of the tenant's connections. Omitted → the default, so every
// caller written before connections existed reads and writes what it always did.

use crate::app_log;
use crate::email::{send_async, EmailKind};
use crate::endpoint_store::downstream_auth_management::{
    delete_downstream_connection, get_downstream_auth, list_downstream_connections,
    normalize_connection, save_downstream_auth, SaveDownstreamAuthRequest, TenantDownstreamAuth,
};
use crate::endpoint_store::StoreError;
use crate::endpoint_store::tenant_management::get_default_tenant;
use crate::endpoint_store::EndpointStore;
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize)]
pub struct EmailQuery {
    pub email: String,
    #[serde(default)]
    pub connection: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ConnectionQuery {
    #[serde(default)]
    pub connection: Option<String>,
}

fn bad_connection(e: StoreError) -> HttpResponse {
    HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": e.to_string()}))
}

/// What the dashboard may see of every connection: its name and mode, never a
/// credential. The full record of one connection is `auth`, which the gateway
/// redacts before it reaches a browser; a list of full records would need the
/// same treatment for each, and nothing needs more than this.
fn connection_summaries(all: &[TenantDownstreamAuth]) -> Vec<serde_json::Value> {
    all.iter()
        .map(|c| serde_json::json!({
            "connection": c.connection,
            "auth_mode": c.auth_mode,
            "updated_at": c.updated_at,
        }))
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct SaveAuthBody {
    pub email: String,
    #[serde(default)]
    pub connection: Option<String>,
    pub auth_mode: String,
    pub service_account_json: Option<String>,
    pub target_audience: Option<String>,
    pub bearer_token: Option<String>,
    pub custom_headers: Option<serde_json::Value>,
    pub per_user_scheme: Option<String>,
    pub per_user_header: Option<String>,
    pub per_user_verify_url: Option<String>,
    pub per_user_identity_pointer: Option<String>,
    // client_credentials
    pub token_url: Option<String>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scope: Option<String>,
    pub client_auth_style: Option<String>,
    pub authorize_url: Option<String>,
}

pub async fn get_downstream_auth_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    // This response carries the tenant's bearer token, custom headers and
    // service-account JSON. An email in a query string is not authentication.
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let connection = match normalize_connection(query.connection.as_deref()) {
        Ok(c) => c,
        Err(e) => return bad_connection(e),
    };

    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        // A first sign-in, before the setup step: the dashboard reads this to
        // open the setup, which creates the workspace.
        Err(e) if crate::endpoint_store::tenant_management::is_no_workspace(&e) => {
            return HttpResponse::Ok().json(serde_json::json!({"success": true, "no_workspace": true}));
        }
        Err(e) => {
            app_log!(error, error = %e, "get_downstream_auth: tenant lookup failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Tenant not found"}));
        }
    };

    // Also surface the tenant's OAuth client IDs so the dashboard can display them.
    // The identity provider is surfaced as issuer and client id only — never the
    // secret. The dashboard needs to know one is configured, because at authorize
    // time it takes precedence over every other sign-in method.
    let (mcp_client_id, google_client_id, allow_api0_signin, idp_issuer, idp_client_id, api0_signin_members_only): (
        Option<String>,
        Option<String>,
        bool,
        Option<String>,
        Option<String>,
        bool,
    ) = match store.get_conn(Some(&tenant.id)).await {
        Ok(client) => client
            .query_opt(
                "SELECT mcp_client_id, google_client_id, allow_api0_signin,
                        idp_issuer, idp_client_id, api0_signin_members_only
                 FROM tenants WHERE id = $1",
                &[&tenant.id],
            )
            .await
            .ok()
            .flatten()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4), row.get(5)))
            .unwrap_or((None, None, false, None, None, true)),
        Err(_) => (None, None, false, None, None, true),
    };

    let connections = list_downstream_connections(&store, &tenant.id)
        .await
        .map(|all| connection_summaries(&all))
        .unwrap_or_default();

    match get_downstream_auth(&store, &tenant.id, &connection).await {
        Ok(Some(auth)) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "auth": auth,
            "connections": connections,
            "tenant_name": tenant.name,
            "mcp_client_id": mcp_client_id,
            "google_client_id": google_client_id,
            "allow_api0_signin": allow_api0_signin,
            "api0_signin_members_only": api0_signin_members_only,
            "idp_issuer": idp_issuer,
            "idp_client_id": idp_client_id
        })),
        Ok(None) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "auth": {
                "tenant_id": tenant.id,
                "connection": connection,
                "auth_mode": "none",
                "service_account_json": null,
                "target_audience": null,
                "bearer_token": null,
                "custom_headers": null,
                "per_user_scheme": null,
                "per_user_header": null,
                "per_user_verify_url": null,
                "per_user_identity_pointer": null,
                "token_url": null,
                "client_id": null,
                "client_secret": null,
                "scope": null,
                "client_auth_style": null,
                "authorize_url": null,
                "updated_at": null
            },
            "connections": connections,
            "tenant_name": tenant.name,
            "mcp_client_id": mcp_client_id,
            "google_client_id": google_client_id,
            "allow_api0_signin": allow_api0_signin,
            "api0_signin_members_only": api0_signin_members_only,
            "idp_issuer": idp_issuer,
            "idp_client_id": idp_client_id
        })),
        Err(e) => {
            app_log!(error, error = %e, "get_downstream_auth: DB error");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}))
        }
    }
}

pub async fn save_downstream_auth_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SaveAuthBody>,
) -> impl Responder {
    // Writing here decides what credential every one of the tenant's tool calls
    // carries. The gateway binds the email to a verified user before proxying.
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant = match get_default_tenant(&store, &body.email).await {
        Ok(t) => t,
        Err(e) => {
            app_log!(error, error = %e, "save_downstream_auth: tenant lookup failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Tenant not found"}));
        }
    };

    let req = SaveDownstreamAuthRequest {
        connection:           body.connection.clone(),
        auth_mode:            body.auth_mode.clone(),
        service_account_json: body.service_account_json.clone(),
        target_audience:      body.target_audience.clone(),
        bearer_token:         body.bearer_token.clone(),
        custom_headers:       body.custom_headers.clone(),
        per_user_scheme:      body.per_user_scheme.clone(),
        per_user_header:      body.per_user_header.clone(),
        per_user_verify_url:  body.per_user_verify_url.clone(),
        per_user_identity_pointer: body.per_user_identity_pointer.clone(),
        token_url:            body.token_url.clone(),
        client_id:            body.client_id.clone(),
        client_secret:        body.client_secret.clone(),
        scope:                body.scope.clone(),
        client_auth_style:    body.client_auth_style.clone(),
        authorize_url:        body.authorize_url.clone(),
    };

    match save_downstream_auth(&store, &tenant.id, &req).await {
        Ok(auth) => {
            // Notify user which provider they just connected (derive from target_audience or auth_mode).
            let provider_label = body.target_audience
                .as_deref()
                .unwrap_or(&body.auth_mode)
                .to_string();
            send_async(store.as_ref().clone(), body.email.clone(), EmailKind::ProviderConnected {
                provider: provider_label,
            });
            HttpResponse::Ok().json(serde_json::json!({ "success": true, "auth": auth }))
        },
        Err(e @ StoreError::InvalidInput(_)) => bad_connection(e),
        Err(e) => {
            app_log!(error, error = %e, "save_downstream_auth: DB error");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}))
        }
    }
}

/// Internal handler — called by the gateway with a direct tenant_id
/// (avoids going through the email→tenant lookup).
pub async fn get_downstream_auth_by_id_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    query: web::Query<ConnectionQuery>,
) -> impl Responder {
    // Credentials keyed by tenant id alone — the most sensitive read in the
    // store, and the one with the least to go on.
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant_id = path.into_inner();
    let connection = match normalize_connection(query.connection.as_deref()) {
        Ok(c) => c,
        Err(e) => return bad_connection(e),
    };
    match get_downstream_auth(&store, &tenant_id, &connection).await {
        Ok(Some(auth)) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "auth": auth
        })),
        // `found: false` lets the gateway tell a default with nothing saved —
        // a valid "no auth" — from a named connection that does not exist,
        // which must fail the call rather than send it unauthenticated.
        Ok(None) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "found": false,
            "auth": { "auth_mode": "none", "connection": connection }
        })),
        Err(e) => {
            app_log!(error, error = %e, "get_downstream_auth_by_id: DB error");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false}))
        }
    }
}

/// DELETE /api/user/downstream-auth?email=…&connection=… — remove a named
/// connection of the caller's own tenant, and everyone's secrets for it.
pub async fn delete_downstream_connection_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let connection = match normalize_connection(query.connection.as_deref()) {
        Ok(c) => c,
        Err(e) => return bad_connection(e),
    };

    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        Err(e) => {
            app_log!(error, error = %e, "delete_downstream_connection: tenant lookup failed");
            return HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "Tenant not found"}));
        }
    };

    match delete_downstream_connection(&store, &tenant.id, &connection).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({"success": true})),
        Ok(false) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "No such connection"})),
        Err(e @ StoreError::InvalidInput(_)) => bad_connection(e),
        Err(e) => {
            app_log!(error, error = %e, "delete_downstream_connection: DB error");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": "DB error"}))
        }
    }
}
