// src/mcp_tools_handler.rs
//
// HTTP handlers for the MCP tool registry.
//
// Every route here requires X-Internal-Secret. The reads too: a tool record
// carries its backend_url and static_headers, and those hold credentials. The
// gateway is the only caller, and it verifies the user before proxying.
//
// Routes (all under /api):
//   GET    /mcp-tools/{tenant_id}                — list tools for a tenant
//   GET    /mcp-tools/{tenant_id}/{tool_name}    — lookup single tool (used by gateway)
//   DELETE /mcp-tools/{tenant_id}/{tool_name}    — soft-delete a tool
//
// A tool only ever comes from one of the tenant's API endpoints (see
// sync_endpoints_as_mcp_tools), so nothing here creates one.
//
// And the tenant-facing half, keyed by the caller's email instead of a tenant id.
// The gateway authenticates the caller and binds the email before proxying here:
//
//   GET    /user/mcp-tools?email=...             — list the caller's tools
//   DELETE /user/mcp-tools/{tool_name}?email=... — soft-delete one

use crate::app_log;
use crate::endpoint_store::{EndpointStore, StoreError};
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

use crate::middleware::internal_secret::require_internal_secret;

#[derive(Deserialize)]
pub struct McpQuery {
    pub email: Option<String>,
}

// ── GET /api/mcp-tools/{tenant_id} ───────────────────────────────────────────

pub async fn list_mcp_tools_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    query: web::Query<McpQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant_id = path.into_inner();

    match store.list_mcp_tools(&tenant_id, query.email.as_deref()).await {
        Ok(tools) => HttpResponse::Ok().json(serde_json::json!({ "tools": tools })),
        Err(e) => {
            app_log!(error, tenant_id = %tenant_id, error = %e, "Failed to list MCP tools");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

// ── GET /api/mcp-tools/{tenant_id}/{tool_name} ───────────────────────────────

pub async fn get_mcp_tool_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<(String, String)>,
    query: web::Query<McpQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let (tenant_id, tool_name) = path.into_inner();

    match store.get_mcp_tool(&tenant_id, &tool_name, query.email.as_deref()).await {
        Ok(Some(tool)) => HttpResponse::Ok().json(tool),
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({"success":false,"error":"Tool not found"})),
        // Switched off by a workspace admin: 423 Locked, with who and when, so
        // the gateway can say so instead of "unknown tool" or a 500.
        Err(StoreError::ToolDisabled(body)) => HttpResponse::build(actix_web::http::StatusCode::LOCKED)
            .content_type("application/json")
            .body(body),
        Err(e) => {
            app_log!(error, error = %e, "Failed to get MCP tool");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

// ── DELETE /api/mcp-tools/{tenant_id}/{tool_name} ────────────────────────────

pub async fn delete_mcp_tool_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<(String, String)>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let (tenant_id, tool_name) = path.into_inner();

    match store.delete_mcp_tool(&tenant_id, &tool_name).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({"success":true})),
        Ok(false) => HttpResponse::NotFound()
            .json(serde_json::json!({"success":false,"error":"Tool not found"})),
        Err(e) => {
            app_log!(error, error = %e, "Failed to delete MCP tool");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

// ── Tenant-facing: /api/user/mcp-tools ───────────────────────────────────────
//
// Same registry, reached as "my tools". The email is trusted because only the
// gateway can reach the store, and it binds the email to the verified caller.

use crate::endpoint_store::tenant_management::{get_default_tenant, is_no_workspace};

#[derive(Deserialize)]
pub struct EmailQuery {
    pub email: String,
}

async fn caller_tenant(
    store: &Arc<EndpointStore>,
    email: &str,
) -> Result<crate::endpoint_store::models::Tenant, HttpResponse> {
    get_default_tenant(store, email).await.map_err(|e| {
        if is_no_workspace(&e) {
            return HttpResponse::NotFound()
                .json(serde_json::json!({"success":false,"error":"No workspace yet","no_workspace":true}));
        }
        app_log!(error, email = %email, error = %e, "mcp-tools: tenant lookup failed");
        HttpResponse::InternalServerError()
            .json(serde_json::json!({"success":false,"error":"Tenant not found"}))
    })
}

pub async fn list_my_mcp_tools_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        // A first visit, before the setup step: no workspace has no tools.
        Err(e) if is_no_workspace(&e) => {
            return HttpResponse::Ok()
                .json(serde_json::json!({"success": true, "tools": [], "no_workspace": true}));
        }
        Err(_) => match caller_tenant(&store, &query.email).await {
            Ok(t) => t,
            Err(resp) => return resp,
        },
    };

    match store.list_mcp_tools(&tenant.id, Some(&query.email)).await {
        Ok(tools) => HttpResponse::Ok()
            .json(serde_json::json!({"success": true, "tenant_id": tenant.id, "tools": tools})),
        Err(e) => {
            app_log!(error, error = %e, "Failed to list the caller's MCP tools");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

#[derive(Deserialize)]
pub struct SetConnectionForCallerRequest {
    pub email: String,
    pub tool_names: Vec<String>,
    /// "" or "default" → the tenant default.
    #[serde(default)]
    pub connection: String,
}

/// PUT /api/user/mcp-tools/connection — point the caller's tools at one of
/// their tenant's connections.
pub async fn set_my_tools_connection_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SetConnectionForCallerRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant = match caller_tenant(&store, &body.email).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };

    match crate::endpoint_store::mcp_tools_management::set_tools_connection(
        &store,
        &tenant.id,
        &body.tool_names,
        &body.connection,
    )
    .await
    {
        Ok(updated) => HttpResponse::Ok().json(serde_json::json!({"success": true, "updated": updated})),
        Err(crate::endpoint_store::StoreError::InvalidInput(msg)) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success":false,"error":msg}))
        }
        Err(e) => {
            app_log!(error, error = %e, "Failed to assign tools to a connection");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

pub async fn delete_my_mcp_tool_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let tenant = match caller_tenant(&store, &query.email).await {
        Ok(t) => t,
        Err(resp) => return resp,
    };
    let tool_name = path.into_inner();

    match store.delete_mcp_tool(&tenant.id, &tool_name).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({"success": true})),
        Ok(false) => HttpResponse::NotFound()
            .json(serde_json::json!({"success":false,"error":"Tool not found"})),
        Err(e) => {
            app_log!(error, error = %e, "Failed to delete the caller's MCP tool");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"error":e.to_string()}))
        }
    }
}

// ── Emergency kill switch: /api/user/endpoint-switch ─────────────────────────
//
//   GET /user/endpoint-switch?email=   every group and endpoint with its flag,
//                                      the workspace flag, the recent changes
//   PUT /user/endpoint-switch          { email, scope: all|group|endpoint,
//                                        id?, disabled }  — owner/admin only
//
// The enforcement itself is in endpoint_store::kill_switch.

use crate::endpoint_store::kill_switch::{self, SwitchError};

pub async fn get_endpoint_switch_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    match kill_switch::status(&store, &query.email).await {
        Ok(body) => HttpResponse::Ok().json(body),
        Err(StoreError::NotFound(m)) => {
            HttpResponse::Forbidden().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(e) if crate::endpoint_store::tenant_management::is_no_workspace(&e) => HttpResponse::Ok()
            .json(serde_json::json!({"success":true,"no_workspace":true,"can_change":false,
                                     "all_disabled":null,"groups":[],"audit":[]})),
        Err(e) => {
            app_log!(error, error = %e, "Failed to read the endpoint switch");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"message":"Could not read the endpoint switch"}))
        }
    }
}

#[derive(Deserialize)]
pub struct SetEndpointSwitchRequest {
    pub email: String,
    pub scope: String,
    #[serde(default)]
    pub id: Option<String>,
    pub disabled: bool,
}

pub async fn set_endpoint_switch_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SetEndpointSwitchRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    match kill_switch::set(&store, &body.email, &body.scope, body.id.as_deref(), body.disabled).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(SwitchError::Forbidden(m)) => {
            HttpResponse::Forbidden().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::Invalid(m)) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::NotFound(m)) => {
            HttpResponse::NotFound().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::Store(StoreError::NotFound(m))) => {
            HttpResponse::Forbidden().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::Store(e)) => {
            app_log!(error, error = %e, "Failed to change the endpoint switch");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"message":"Could not change the endpoint switch"}))
        }
    }
}

// ── Caller identity per endpoint: /api/user/endpoint-identity ────────────────
//
//   GET ?email=                                  which endpoints receive it
//   PUT { email, endpoint_id, forward_identity } owner or admin only

pub async fn get_endpoint_identity_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    match crate::endpoint_store::endpoint_identity::status(&store, &query.email).await {
        Ok(body) => HttpResponse::Ok().json(body),
        Err(e) if crate::endpoint_store::tenant_management::is_no_workspace(&e) => HttpResponse::Ok()
            .json(serde_json::json!({"success":true,"no_workspace":true,"can_change":false,"endpoints":{}})),
        Err(StoreError::NotFound(m)) => {
            HttpResponse::Forbidden().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(e) => {
            app_log!(error, error = %e, "Failed to read identity forwarding");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"message":"Could not read the setting"}))
        }
    }
}

#[derive(Deserialize)]
pub struct SetEndpointIdentityRequest {
    pub email: String,
    pub endpoint_id: String,
    pub forward_identity: bool,
}

pub async fn set_endpoint_identity_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SetEndpointIdentityRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    use crate::endpoint_store::endpoint_identity;
    match endpoint_identity::set(&store, &body.email, &body.endpoint_id, body.forward_identity).await {
        Ok(v) => HttpResponse::Ok().json(v),
        Err(SwitchError::Forbidden(m)) | Err(SwitchError::Store(StoreError::NotFound(m))) => {
            HttpResponse::Forbidden().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::Invalid(m)) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::NotFound(m)) => {
            HttpResponse::NotFound().json(serde_json::json!({"success":false,"message":m}))
        }
        Err(SwitchError::Store(e)) => {
            app_log!(error, error = %e, "Failed to change identity forwarding");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success":false,"message":"Could not change the setting"}))
        }
    }
}
