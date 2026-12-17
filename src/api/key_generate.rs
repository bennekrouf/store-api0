use crate::email::{send_async, EmailKind};
use crate::endpoint_store::api_key_management::{generate_api_key_with_options, KeyOptions};
use crate::endpoint_store::{EndpointStore, StoreError};
use serde::Deserialize;

use crate::app_log;
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use std::sync::Arc;
/// `api0_types::keys::GenerateKeyRequest`, plus what the gateway's OAuth token
/// endpoint asks for. Local, because that type lives in the pinned api0-types
/// crate. Without the two extra fields a key is minted as it always was.
#[derive(Deserialize)]
pub struct GenerateKeyBody {
    pub email: String,
    pub key_name: String,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub provider_tenant_id: Option<String>,
    /// An explicit lifetime, in seconds. The OAuth token endpoint sends one
    /// hour; the dashboard sends nothing and keeps the defaults.
    #[serde(default)]
    pub expires_in_secs: Option<i64>,
    /// Start an OAuth token chain that a refresh token can rotate.
    #[serde(default)]
    pub oauth_chain: bool,
}

// Handler for generating a new API key
/// POST /api/user/keys and /api/key/generate. Mints a key for whichever email
/// the body names, so only the gateway may call it: it verifies the person
/// (dashboard sign-in, or an OAuth code) and binds the email first.
pub async fn generate_api_key(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    request: web::Json<GenerateKeyBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let email = &request.email;
    let key_name = &request.key_name;
    let provider_tenant_id = request.provider_tenant_id.as_deref();
    let explicit_tenant_id = request.tenant_id.as_deref();

    app_log!(info,
        email = %email,
        key_name = %key_name,
        tenant_id = ?explicit_tenant_id,
        provider_tenant_id = ?provider_tenant_id,
        "Received HTTP generate API key request"
    );

    // A key for a workspace's tools is that workspace's to give: the same rule
    // the gateway applies before it issues a sign-in code, checked again here
    // so nothing else that asks for a key gets around it.
    if let Some(provider) = provider_tenant_id {
        match crate::endpoint_store::tenant_members::may_connect(&store, provider, email).await {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                app_log!(warn, email = %email, provider_tenant_id = %provider, reason = %reason,
                    "Refused a consumer key");
                return HttpResponse::Forbidden().json(serde_json::json!({
                    "success": false,
                    "error": reason,
                }));
            }
            Err(e) => {
                app_log!(error, error = %e, "Could not check who may connect");
                return HttpResponse::InternalServerError().json(serde_json::json!({
                    "success": false,
                    "error": "Could not check access to this workspace",
                }));
            }
        }
    }

    let options = KeyOptions {
        expires_in_secs: request.expires_in_secs,
        oauth_chain: request.oauth_chain,
    };
    match generate_api_key_with_options(&store, email, key_name, explicit_tenant_id, provider_tenant_id, options).await {
        Ok(minted) => {
            let key = minted.key;
            let key_prefix = minted.key_prefix;
            app_log!(info, email = %email, key_prefix = %key_prefix, "Successfully generated API key");

            send_async(store.as_ref().clone(), email.clone(), EmailKind::KeyCreated {
                key_prefix: key_prefix.clone(),
                key_name: key_name.clone(),
            });

            // Send Welcome email on first key if not already sent.
            let store2 = store.as_ref().clone();
            let email2 = email.clone();
            let kp = key_prefix.clone();
            tokio::spawn(async move {
                if let Ok(client) = store2.get_admin_conn().await {
                    let sent: bool = client
                        .query_one("SELECT COALESCE(welcome_sent, false) FROM user_preferences WHERE email = $1", &[&email2])
                        .await
                        .map(|r| r.get(0))
                        .unwrap_or(true); // if row missing, skip
                    if !sent {
                        let _ = client.execute(
                            "UPDATE user_preferences SET welcome_sent = true WHERE email = $1",
                            &[&email2],
                        ).await;
                        let credits = client
                            .query_one("SELECT COALESCE(t.credit_balance,0) FROM user_preferences up JOIN tenants t ON up.default_tenant_id = t.id WHERE up.email = $1", &[&email2])
                            .await
                            .map(|r| r.get::<_, i64>(0))
                            .unwrap_or(0);
                        send_async(store2.clone(), email2.clone(), EmailKind::Welcome {
                            name: email2.split('@').next().unwrap_or("there").to_string(),
                            key_prefix: kp,
                            credits,
                        });
                    }
                }
            });

            HttpResponse::Ok().json(serde_json::json!({
                "success": true,
                "message": "API key generated successfully",
                "key": key,
                "keyPrefix": key_prefix,
                "keyId": minted.key_id,
                "expiresAt": minted.expires_at.map(|t| t.to_rfc3339()),
            }))
        }
        Err(StoreError::InvalidInput(msg)) => {
            HttpResponse::BadRequest().json(serde_json::json!({ "success": false, "message": msg }))
        }
        Err(e) => {
            app_log!(error,
                error = %e,
                email = %email,
                "Failed to generate API key"
            );
            HttpResponse::InternalServerError().json(serde_json::json!({
                "success": false,
                "message": format!("Failed to generate API key: {}", e),
            }))
        }
    }
}
