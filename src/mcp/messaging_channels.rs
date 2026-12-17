// src/mcp/messaging_channels.rs
//
// HTTP surface for messaging channels. All behind X-Internal-Secret.
//
//   PUT    /user/messaging-channels               — register (gateway-proxied)
//   GET    /user/messaging-channels?email=…       — the caller's channels
//   DELETE /user/messaging-channels/{channel}?email=…
//   PUT    /user/channel-label                    — name a channel { email, channel, label }
//   GET    /user/channel-brand?email=…&channel=…  — the channel's app branding
//   PUT    /user/channel-brand                    — replace it { email, channel, brand }
//   GET    /internal/messaging-channels/{channel}/{channel_ref}  — for the bridge

use crate::app_log;
use crate::endpoint_store::messaging_channels::{
    channel_for_bridge, delete_channel, list_channels, register_channel, set_channel_label,
    RegisterChannel,
};
use crate::endpoint_store::channel_brand::{get_channel_brand, set_channel_brand, AppBrand};
use crate::endpoint_store::tenant_management::{get_default_tenant, is_no_workspace};
use crate::endpoint_store::{EndpointStore, StoreError};
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

fn fail(e: StoreError) -> HttpResponse {
    match e {
        StoreError::InvalidInput(msg) => {
            HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": msg}))
        }
        // No workspace yet is a state, not a failure: nothing to act on.
        other if is_no_workspace(&other) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": other.to_string()})),
        other => {
            app_log!(error, error = %other, "Messaging channel operation failed");
            HttpResponse::InternalServerError()
                .json(serde_json::json!({"success": false, "error": other.to_string()}))
        }
    }
}

#[derive(Deserialize)]
pub struct RegisterBody {
    pub email: String,
    pub channel: String,
    pub channel_ref: String,
    pub credential: String,
    #[serde(default)]
    pub display_ref: String,
    pub webhook_secret: String,
    #[serde(default)]
    pub system_prompt: String,
}

pub async fn register_channel_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<RegisterBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let tenant = match get_default_tenant(&store, &body.email).await {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let r = RegisterChannel {
        channel: &body.channel,
        channel_ref: &body.channel_ref,
        credential: &body.credential,
        display_ref: &body.display_ref,
        webhook_secret: &body.webhook_secret,
        system_prompt: &body.system_prompt,
    };
    match register_channel(&store, &tenant.id, r).await {
        Ok(c) => HttpResponse::Ok().json(serde_json::json!({"success": true, "channel": c})),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub struct EmailQuery {
    pub email: String,
}

/// Longest label accepted. It is a name in a list, not a description.
const MAX_LABEL_CHARS: usize = 60;

#[derive(Debug, Deserialize)]
pub struct LabelRequest {
    pub email: String,
    pub channel: String,
    pub label: String,
}

/// Name one of the caller's workspace's channels, WhatsApp included. The
/// gateway binds `email` to the signed-in user.
pub async fn set_channel_label_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<LabelRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let label = body.label.trim();
    if label.chars().count() > MAX_LABEL_CHARS {
        return HttpResponse::BadRequest().json(serde_json::json!({
            "success": false,
            "error": format!("A label is at most {} characters", MAX_LABEL_CHARS),
        }));
    }
    let tenant = match get_default_tenant(&store, &body.email).await {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    match set_channel_label(&store, &tenant.id, &body.channel, label).await {
        Ok(true) => HttpResponse::Ok().json(serde_json::json!({"success": true, "channel": body.channel, "label": label})),
        Ok(false) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "This tenant has no such channel"})),
        Err(e) => fail(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct BrandQuery {
    pub email: String,
    pub channel: String,
}

/// The branding of one of the caller's workspace's channels (the Teams app's
/// icons, colour and links). The gateway binds `email` to the signed-in user.
pub async fn get_channel_brand_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<BrandQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    match get_channel_brand(&store, &tenant.id, &query.channel).await {
        Ok(Some(brand)) => HttpResponse::Ok().json(serde_json::json!({"success": true, "brand": brand})),
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "This tenant has no such channel"})),
        Err(e) => fail(e),
    }
}

#[derive(Debug, Deserialize)]
pub struct BrandRequest {
    pub email: String,
    pub channel: String,
    #[serde(default)]
    pub brand: AppBrand,
}

/// Replace the branding of one of the caller's workspace's channels.
pub async fn set_channel_brand_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<BrandRequest>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let body = body.into_inner();
    let brand = match body.brand.validated() {
        Ok(b) => b,
        Err(msg) => return HttpResponse::BadRequest().json(serde_json::json!({"success": false, "error": msg})),
    };
    let tenant = match get_default_tenant(&store, &body.email).await {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    match set_channel_brand(&store, &tenant.id, &body.channel, &brand).await {
        Ok(true) => {
            app_log!(info, tenant_id = %tenant.id, channel = %body.channel, has_icons = brand.color_png.is_some(), "Channel brand saved");
            HttpResponse::Ok().json(serde_json::json!({"success": true, "brand": brand}))
        }
        Ok(false) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "This tenant has no such channel"})),
        Err(e) => fail(e),
    }
}

pub async fn list_channels_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        // Before the setup step the dashboard reads this on a first visit:
        // an account with no workspace has no channels.
        Err(e) if is_no_workspace(&e) => {
            return HttpResponse::Ok()
                .json(serde_json::json!({"success": true, "channels": [], "no_workspace": true}));
        }
        Err(e) => return fail(e),
    };
    match list_channels(&store, &tenant.id).await {
        Ok(list) => HttpResponse::Ok().json(serde_json::json!({"success": true, "channels": list})),
        Err(e) => fail(e),
    }
}

pub async fn delete_channel_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<String>,
    query: web::Query<EmailQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    match delete_channel(&store, &tenant.id, &path.into_inner()).await {
        // The credential goes back to the gateway so it can deregister the
        // webhook with the platform. This is the last time it is ever read.
        Ok(Some(credential)) => {
            HttpResponse::Ok().json(serde_json::json!({"success": true, "credential": credential}))
        }
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "No such channel"})),
        Err(e) => fail(e),
    }
}

pub async fn channel_for_bridge_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    path: web::Path<(String, String)>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let (channel, channel_ref) = path.into_inner();
    match channel_for_bridge(&store, &channel, &channel_ref).await {
        Ok(Some(c)) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "tenant_id": c.tenant_id,
            "credential": c.credential,
            "webhook_secret": c.webhook_secret,
            "system_prompt": c.system_prompt,
        })),
        Ok(None) => HttpResponse::NotFound()
            .json(serde_json::json!({"success": false, "error": "Unknown channel"})),
        Err(e) => fail(e),
    }
}
