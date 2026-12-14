// src/mcp_client_id_handler.rs
// GET  /api/tenant/by-client-id/{client_id}  — used by gateway to resolve provider
// PUT  /api/user/mcp-client-id               — used by dashboard to set client_id + Google OAuth config

use crate::app_log;
use crate::endpoint_store::tenant_management::{get_tenant_by_mcp_client_id, set_mcp_client_id};
use crate::endpoint_store::tenant_members::may_connect;
use crate::endpoint_store::EndpointStore;
use actix_web::{web, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

/// Gateway calls GET /api/tenant/by-client-id/{client_id}
/// Returns { tenant_id, name, google_client_id? } or 404.
pub async fn get_by_client_id_handler(
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
) -> impl Responder {
    let client_id = path.into_inner();
    match get_tenant_by_mcp_client_id(&store, &client_id).await {
        Ok(Some((tenant, google_client_id, allow_api0_signin))) => {
            HttpResponse::Ok().json(serde_json::json!({
                "success": true,
                "tenant_id": tenant.id,
                "name": tenant.name,
                "google_client_id": google_client_id,
                // How this tenant's people sign in. The gateway refuses the
                // consent flow when neither is configured.
                "allow_api0_signin": allow_api0_signin,
            }))
        }
        Ok(None) => HttpResponse::NotFound().json(serde_json::json!({
            "success": false,
            "error": "No tenant registered with that client_id"
        })),
        Err(e) => {
            app_log!(error, error = %e, client_id = %client_id, "get_by_client_id failed");
            HttpResponse::InternalServerError().json(serde_json::json!({ "success": false }))
        }
    }
}

#[derive(Deserialize)]
pub struct SetClientIdBody {
    pub email: String,
    /// Absent leaves the stored value; `null` clears it. The wizard sends only
    /// the fields it means to change.
    #[serde(default, deserialize_with = "crate::admin::tenant_overview::double_option")]
    pub mcp_client_id: Option<Option<String>>,
    /// Google OAuth 2.0 Web Client ID — used by the api0 authorize page to sign in
    /// end-users via Google Identity Services (not Firebase-specific).
    #[serde(default, deserialize_with = "crate::admin::tenant_overview::double_option")]
    pub google_client_id: Option<Option<String>>,
    /// Let people sign in with their own api0 account. Omitted leaves it as it is —
    /// saving a client id must not silently widen who can reach this workspace.
    pub allow_api0_signin: Option<bool>,
    /// With api0 sign-in: only members and invited people (true), or any api0
    /// account (false). Omitted leaves it as it is.
    pub api0_signin_members_only: Option<bool>,
}

/// Dashboard calls PUT /api/user/mcp-client-id
pub async fn set_client_id_handler(
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<SetClientIdBody>,
) -> impl Responder {
    fn as_ref(v: &Option<Option<String>>) -> Option<Option<&str>> {
        v.as_ref().map(|inner| inner.as_deref())
    }

    match set_mcp_client_id(
        &store,
        &body.email,
        as_ref(&body.mcp_client_id),
        as_ref(&body.google_client_id),
        body.allow_api0_signin,
        body.api0_signin_members_only,
    )
    .await
    {
        Ok(()) => {
            app_log!(
                info,
                email = %body.email,
                mcp_client_id = ?body.mcp_client_id,
                google_client_id = ?body.google_client_id,
                allow_api0_signin = ?body.allow_api0_signin,
                api0_signin_members_only = ?body.api0_signin_members_only,
                "tenant sign-in configuration updated"
            );
            HttpResponse::Ok().json(serde_json::json!({ "success": true }))
        }
        Err(e) => {
            app_log!(error, error = %e, "set_mcp_client_id failed");
            HttpResponse::InternalServerError().json(serde_json::json!({ "success": false }))
        }
    }
}

#[derive(Deserialize)]
pub struct MayConnectQuery {
    pub tenant_id: String,
    pub email: String,
}

/// Gateway calls GET /api/tenant/may-connect?tenant_id=…&email=… before it
/// issues a sign-in code for a workspace: `{ allowed, reason? }`.
pub async fn may_connect_handler(
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<MayConnectQuery>,
) -> impl Responder {
    match may_connect(&store, &query.tenant_id, &query.email).await {
        Ok(Ok(())) => HttpResponse::Ok().json(serde_json::json!({ "success": true, "allowed": true })),
        Ok(Err(reason)) => {
            app_log!(warn, tenant_id = %query.tenant_id, email = %query.email, reason = %reason,
                "Refused a connection to a workspace");
            HttpResponse::Ok().json(serde_json::json!({ "success": true, "allowed": false, "reason": reason }))
        }
        Err(e) => {
            app_log!(error, error = %e, "may_connect failed");
            HttpResponse::InternalServerError().json(serde_json::json!({ "success": false }))
        }
    }
}
