// src/mcp/oauth_codes.rs
//
// Internal HTTP surface for spending an OAuth authorization code. Requires
// X-Internal-Secret: only the gateway's token endpoint calls it.
//
//   POST /internal/oauth-code/redeem   { "jti": "…" }
//        200 → first redemption, go ahead
//        409 → already redeemed, refuse the exchange

use crate::app_log;
use crate::endpoint_store::oauth_codes::redeem_code;
use crate::endpoint_store::{EndpointStore, StoreError};
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
pub struct RedeemRequest {
    pub jti: String,
}

pub async fn redeem_code_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<RedeemRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    match redeem_code(&store, &body.jti).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({"success": true})),
        Ok(false) => {
            app_log!(warn, "An OAuth authorization code was presented a second time");
            HttpResponse::Conflict()
                .json(serde_json::json!({"success": false, "error": "Code already redeemed"}))
        }
        Err(StoreError::InvalidInput(msg)) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": msg}))
        }
        Err(e) => {
            app_log!(error, error = %e, "Could not record an OAuth code redemption");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": e.to_string()}))
        }
    }
}

// ── Refresh tokens ────────────────────────────────────────────────────────────
//
//   POST /internal/oauth-token/rotate
//        { "jti", "expires_at" (unix secs), "email", "provider_tenant_id"?,
//          "family", "key_id", "expires_in_secs" }
//        200 → { key, keyId, expiresAt }: the old key is revoked, here is the next
//        409 → { reason: "replayed" }: spent before; the whole chain is revoked
//        401 → { reason: "key_gone" }: the key it replaces is revoked or not its own
//        403 → { reason: "not_allowed", error }: may no longer connect; chain revoked
//
// The gateway has checked the token's signature and expiry; this spends it.

use crate::endpoint_store::api_key_management::{rotate_oauth_key, RefreshClaims, RotateOutcome};

#[derive(Deserialize)]
pub struct RotateRequest {
    pub jti: String,
    pub expires_at: i64,
    pub email: String,
    #[serde(default)]
    pub provider_tenant_id: Option<String>,
    pub family: String,
    pub key_id: String,
    pub expires_in_secs: i64,
}

pub async fn rotate_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<RotateRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }

    let Some(expires_at) = chrono::DateTime::from_timestamp(body.expires_at, 0) else {
        return HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": "expires_at is not a time"}));
    };
    let claims = RefreshClaims {
        jti: &body.jti,
        expires_at,
        email: &body.email,
        provider_tenant_id: body.provider_tenant_id.as_deref(),
        family: &body.family,
        key_id: &body.key_id,
    };

    match rotate_oauth_key(&store, &claims, body.expires_in_secs).await {
        Ok(RotateOutcome::Rotated(k)) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "key": k.key,
            "keyId": k.key_id,
            "expiresAt": k.expires_at.map(|t| t.to_rfc3339()),
        })),
        Ok(RotateOutcome::Replayed) => HttpResponse::Conflict()
            .json(serde_json::json!({"success": false, "reason": "replayed"})),
        Ok(RotateOutcome::KeyGone) => HttpResponse::Unauthorized()
            .json(serde_json::json!({"success": false, "reason": "key_gone"})),
        Ok(RotateOutcome::NotAllowed(reason)) => {
            app_log!(warn, email = %body.email, provider_tenant_id = ?body.provider_tenant_id, reason = %reason,
                "Refused a refresh: may no longer connect; revoked the chain");
            HttpResponse::Forbidden()
                .json(serde_json::json!({"success": false, "reason": "not_allowed", "error": reason}))
        }
        Err(StoreError::InvalidInput(msg)) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": msg}))
        }
        Err(e) => {
            app_log!(error, error = %e, "Could not rotate an OAuth key");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": e.to_string()}))
        }
    }
}
