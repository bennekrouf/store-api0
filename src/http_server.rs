use crate::api::tenant_usage::get_tenant_stats;
use crate::api::group_add::add_api_group;
use crate::mcp::downstream_auth::{
    delete_downstream_connection_handler, get_downstream_auth_handler,
    get_downstream_auth_by_id_handler, save_downstream_auth_handler,
};
use crate::mcp::client_id::{get_by_client_id_handler, may_connect_handler, set_client_id_handler};
use crate::admin::model_config::{get_ai_config_public, get_model_config, update_model_config};
use crate::admin::connectors_overview::{connectors_overview, messaging_channels_for_tenant};
use crate::admin::tenant_overview::{
    add_consumers, delete_tenant, prune_empty_tenants, tenants_overview, update_tenant_config,
};
use crate::admin::user_roles::{delete_user_role, get_user_role, list_user_roles, set_user_role};
use crate::whatsapp::channel::{
    delete_channel, get_channel, lookup_channel_by_tenant_internal, lookup_channel_internal,
    register_channel,
};
use crate::whatsapp::dead_letter::{insert_failed_message, list_failed_messages};
use crate::whatsapp::session::{cleanup_stale_sessions, get_session, update_session};
use crate::email::{get_smtp_config_handler, send_email_handler, update_smtp_config_handler, broadcast_whats_new_handler};
use crate::payment::admin::admin_credit_handler;
use crate::api::key_consumer::generate_consumer_key_handler;
use crate::api::providers::list_providers_handler;
use crate::api::key_consumer_self_service::{
    generate_self_service_key, list_self_service_keys,
};
use crate::mcp::messaging_channels::{
    channel_for_bridge_handler, delete_channel_handler, list_channels_handler,
    register_channel_handler,
};
use crate::mcp::channel_inbound::{record_inbound_handler, tenant_inbound_handler};
use crate::mcp::channel_identities::{
    create_link_code_handler, list_identities_handler, redeem_handler, resolve_handler,
    unlink_identity_handler,
};
use crate::mcp::idp::{
    consume_auth_request_handler, delete_tenant_idp_handler, get_tenant_idp_handler,
    remember_auth_request_handler, save_tenant_idp_handler,
};
use crate::mcp::user_credentials::{
    delete_credential_handler, encrypt_legacy_secrets_handler, get_credential_secret_handler,
    list_credentials_handler, save_credential_handler,
};
use crate::mcp::tools::{
    delete_mcp_tool_handler, delete_my_mcp_tool_handler, get_mcp_tool_handler,
    list_mcp_tools_handler, list_my_mcp_tools_handler,
};
use crate::mcp::instructions::{
    get_mcp_instructions_handler, get_my_mcp_instructions_handler,
    save_my_mcp_instructions_handler,
};
use crate::app_log;
use crate::api::group_delete::delete_api_group;
use crate::api::endpoint_delete::delete_endpoint;
use crate::endpoint_store::EndpointStore;
use crate::infra::formatter::YamlFormatter;
use crate::api::key_generate::generate_api_key;
use crate::api::group_get::get_api_groups;
use crate::api::usage_key::get_api_key_usage;
use crate::api::key_status::get_api_keys_status;
use crate::api::usage_get_logs::get_api_usage_logs;
use crate::api::domains::get_authorized_domains;
use crate::payment::balance::get_credit_balance_handler;
use crate::payment::transactions::get_credit_transactions_handler;
use crate::user::get::get_user_preferences;
use crate::user::prefs::{get_user_prefs, patch_user_prefs, put_user_prefs};
use crate::infra::health;
use crate::api::usage_log::log_api_usage;
use crate::api::endpoint_manage::manage_endpoint;
use crate::payment::payment::{
    confirm_payment_handler, create_payment_intent_handler, get_payment_history_handler,
};
use crate::payment::service::PaymentService;
use crate::user::reset::reset_user_preferences;
use crate::api::key_revoke_all::revoke_all_api_keys_handler;
use crate::api::key_revoke::revoke_api_key_handler;
use crate::api::group_update::update_api_group;
use crate::payment::update_balance::update_credit_balance_handler;
use crate::user::update::update_user_preferences;
use crate::api::tenant_name::update_tenant_name_handler;
use crate::api::config_upload::upload_api_config;
use crate::api::reference_upload;
use crate::api::key_validate::validate_api_key;
use crate::api::tenant_management::{verify_tenant_access, list_user_tenants, set_active_tenant};
use crate::api::tenant_members;
use crate::middleware::error_handler::handle_internal_server_error;
use actix_cors::Cors;
use actix_web::middleware::{ErrorHandlers, Logger};
use actix_web::{http::StatusCode, web, App, HttpServer};
use std::sync::Arc;
// use actix_web::{web, HttpResponse, Responder};
use std::net::SocketAddr;
use tokio::task;

// Server startup function
pub async fn start_http_server(
    store: Arc<EndpointStore>,
    formatter: Arc<YamlFormatter>,
    payment_service: Arc<PaymentService>,
    firebase_project_id: String,
    host: &str,
    port: u16,
) -> std::io::Result<()> {
    let addr = format!("{}:{}", host, port);
    let addr = addr.parse::<SocketAddr>().unwrap();
    let store_clone = store.clone();
    let formatter_clone = formatter.clone();
    let payment_service_clone = payment_service.clone();
    let firebase_project_id_clone = firebase_project_id.clone();

    // Run Actix Web in a blocking task to avoid Send issues
    let _ = task::spawn_blocking(move || {
        let sys = actix_web::rt::System::new();
        sys.block_on(async move {
            app_log!(info, "Starting HTTP server at {}", addr);

            HttpServer::new(move || {
                // Configure CORS
                let cors = Cors::default()
                    .allow_any_origin()
                    .allow_any_method()
                    .allow_any_header()
                    .max_age(3600);

                App::new()
                    .wrap(Logger::default())
                    .wrap(
                        ErrorHandlers::new()
                            .handler(StatusCode::INTERNAL_SERVER_ERROR, handle_internal_server_error)
                    )
                    .wrap(cors)
                    // .wrap(ApiKeyAuth::new(store_clone.clone()))
                    .app_data(web::Data::new(store_clone.clone()))
                    .app_data(web::Data::new(formatter_clone.clone()))
                    .app_data(web::Data::new(payment_service_clone.clone()))
                    // Firebase project ID — used by AdminUser extractor
                    .app_data(web::Data::new(firebase_project_id_clone.clone()))
                    .service(
                        web::scope("/api")
                            // The internal secret on every route but the few
                            // named in middleware/internal_secret.rs.
                            .wrap(actix_web::middleware::from_fn(crate::middleware::internal_secret::guard))
                            // API groups endpoints
                            .route("/upload", web::post().to(upload_api_config))
                            .route(
                                "/reference-data/upload",
                                web::post().to(reference_upload::upload_reference_data),
                            )
                            .route("/groups/{email}", web::get().to(get_api_groups))
                            .route("/group", web::post().to(add_api_group))
                            .route("/group", web::put().to(update_api_group))
                            .route("/endpoint", web::post().to(manage_endpoint))
                            .route("/domains/authorized", web::get().to(get_authorized_domains))
                            .route("/user/usage/log", web::post().to(log_api_usage))
                            .route(
                                "/user/usage/logs/{email}/{key_id}",
                                web::get().to(get_api_usage_logs),
                            )
                            .route(
                                "/groups/{email}/{group_id}",
                                web::delete().to(delete_api_group),
                            )
                            // User preferences endpoints
                            .route(
                                "/user/preferences/{email}",
                                web::get().to(get_user_preferences),
                            )
                            .route("/user/preferences", web::post().to(update_user_preferences))
                            .route(
                                "/user/preferences/{email}",
                                web::delete().to(reset_user_preferences),
                            )
                            // Updated API key endpoints
                            .route("/user/keys/{tenant_id}", web::get().to(get_api_keys_status))
                            .route("/user/keys", web::post().to(generate_api_key))
                            .route(
                                "/user/keys/{tenant_id}/{key_id}",
                                web::delete().to(revoke_api_key_handler),
                            )
                            .route(
                                "/user/keys/{tenant_id}",
                                web::delete().to(revoke_all_api_keys_handler),
                            )
                            // Credit balance endpoints
                            .route(
                                "/user/credits/{tenant_id}",
                                web::get().to(get_credit_balance_handler),
                            )
                            .route(
                                "/user/credits",
                                web::post().to(update_credit_balance_handler),
                            )
                            // A partner's charge: the plan's credits first, then the balance.
                            .route(
                                "/user/credits/spend",
                                web::post().to(crate::payment::spend::spend_handler),
                            )
                            .route(
                                "/user/credit-transactions/{tenant_id}",
                                web::get().to(get_credit_transactions_handler),
                            )
                            // Key validation and usage
                            .route("/key/validate", web::post().to(validate_api_key))
                            .route("/internal/key/acts-for", web::get().to(crate::api::key_acts_for::acts_for_handler))
                            // Alias used by the gateway's OAuth token-exchange flow
                            .route("/key/generate", web::post().to(generate_api_key))
                            .route(
                                "/endpoints/{email}/{endpoint_id}",
                                web::delete().to(delete_endpoint),
                            )
                            .route(
                                "/key/usage/{email}/{key_id}",
                                web::get().to(get_api_key_usage),
                            )
                            .route("/health", web::get().to(health::health_check))
                            // Payment (Stripe) endpoints
                            .route("/payments/intent", web::post().to(create_payment_intent_handler))
                            .route("/payments/confirm", web::post().to(confirm_payment_handler))
                            .route("/payments/history/{tenant_id}", web::get().to(get_payment_history_handler))
                            // Plans, subscriptions and their licences (X-Internal-Secret, gateway-proxied)
                            .route("/plans", web::get().to(crate::payment::plans::public_plans_handler))
                            .route("/plans/checkout", web::post().to(crate::payment::subscription::checkout_handler))
                            .route("/plans/subscription/{email}", web::get().to(crate::payment::subscription::subscription_handler))
                            .route("/plans/portal", web::post().to(crate::payment::subscription::portal_handler))
                            .route("/plans/cancel", web::post().to(crate::payment::subscription::cancel_handler))
                            .route("/plans/licence/rotate", web::post().to(crate::payment::subscription::rotate_licence_handler))
                            .route("/plans/session/{session_id}", web::get().to(crate::payment::subscription::session_handler))
                            .route("/plans/free", web::post().to(crate::payment::subscription::free_handler))
                            .route("/internal/licence/status", web::post().to(crate::payment::subscription::licence_status_handler))
                            .route("/internal/licence/portal", web::post().to(crate::payment::subscription::licence_portal_handler))
                            .route("/internal/licence/email", web::post().to(crate::payment::subscription::licence_email_handler))
                            .route("/plans/usage/{email}", web::get().to(crate::payment::llm_wallet::usage_handler))
                            .route("/admin/plans", web::get().to(crate::payment::plans::admin_plans_handler))
                            .route("/admin/plans/{id}", web::put().to(crate::payment::plans::save_plan_handler))
                            .route("/admin/plans-pricing", web::put().to(crate::payment::plans::save_pricing_handler))
                            // Workspace plans: seats, credits and overage, per workspace (payment::workspace_plans)
                            .route("/workspace-plans", web::get().to(crate::payment::workspace_plans::public_plans_handler))
                            .route("/workspace-plans/current", web::get().to(crate::payment::workspace_plans::current_handler))
                            .route("/workspace-plans/checkout", web::post().to(crate::payment::workspace_plans::checkout_handler))
                            .route("/workspace-plans/change", web::post().to(crate::payment::workspace_plans::change_handler))
                            .route("/workspace-plans/portal", web::post().to(crate::payment::workspace_plans::portal_handler))
                            .route("/admin/workspace-plans", web::get().to(crate::payment::workspace_plans::admin_handler))
                            .route("/admin/workspace-plans/grant", web::post().to(crate::payment::workspace_plans::grant_handler))
                            .route("/admin/workspace-plans/revoke", web::post().to(crate::payment::workspace_plans::revoke_handler))
                            .route("/admin/workspace-plans-rates", web::put().to(crate::payment::workspace_plans::save_rates_handler))
                            .route("/admin/workspace-plans/{id}", web::put().to(crate::payment::workspace_plans::save_handler))
                            .route("/internal/stripe/webhook", web::post().to(crate::payment::webhook::stripe_webhook_handler))
                            // Admin endpoints (Firebase JWT, admin email only)
                            .route("/admin/credits", web::post().to(admin_credit_handler))
                            // Admin model config (X-Internal-Secret, gateway-facing)
                            .route("/admin/config/models", web::get().to(get_model_config))
                            .route("/admin/config/models", web::put().to(update_model_config))
                            // Messaging assistant's AI provider (super admin, via the gateway)
                            // Super admin: every user and their workspaces, paged
                            .route("/admin/users", web::get().to(crate::admin::users_directory::list_users))
                            .route("/admin/tenant-names", web::get().to(crate::admin::users_directory::tenant_names))
                            // Super admin: move a licence to another plan, delete a user
                            .route("/admin/licences/plan", web::post().to(crate::admin::user_admin::change_licence_plan))
                            .route("/admin/licences/grant", web::post().to(crate::admin::user_admin::grant_licence))
                            .route("/admin/licences/topup", web::post().to(crate::admin::user_admin::top_up_licence))
                            .route("/admin/licences/reveal", web::post().to(crate::admin::user_admin::reveal_licence))
                            .route("/admin/licences/remove", web::post().to(crate::admin::user_admin::remove_licence))
                            .route("/admin/users/delete", web::post().to(crate::admin::user_admin::delete_user))
                            // Super admin: every AI call, its model and tokens, paged
                            .route("/admin/llm-calls", web::get().to(crate::admin::llm_calls::list_llm_calls))
                            // Super admin: the counts above the admin tabs, and AI calls by period
                            .route("/admin/stats", web::get().to(crate::admin::platform_stats::platform_stats))
                            .route("/admin/llm-stats", web::get().to(crate::admin::platform_stats::llm_stats))
                            // Super admin: the provider and model behind each region the apps offer
                            .route("/admin/llm-regions", web::get().to(crate::admin::llm_regions::get_regions))
                            .route("/admin/llm-regions", web::put().to(crate::admin::llm_regions::save_regions))
                            .route("/admin/llm-models", web::put().to(crate::admin::llm_models::save_models))
                            .route("/admin/llm-models/test", web::post().to(crate::admin::llm_models::test_model))
                            .route("/admin/config/assistant/keys/{provider}", web::put().to(crate::admin::assistant_config::set_assistant_key))
                            .route("/admin/config/assistant/keys/{provider}", web::delete().to(crate::admin::assistant_config::delete_assistant_key))
                            .route("/internal/assistant-config", web::get().to(crate::admin::assistant_config::internal_assistant_config))
                            // LLM provider tenant: licence-keyed chat completions (gateway /v1)
                            .route("/internal/llm/authorize", web::post().to(crate::payment::llm_wallet::authorize_handler))
                            .route("/internal/llm/regions", web::get().to(crate::admin::llm_regions::list_regions))
                            .route("/internal/llm/charge", web::post().to(crate::payment::llm_wallet::charge_handler))
                            // Paid tools: the tenant's balance or the caller's plan, by tenants.billing_mode
                            .route("/internal/billing/charge", web::post().to(crate::payment::tenant_billing::charge_handler))
                            .route("/internal/billing/{tenant_id}", web::get().to(crate::payment::tenant_billing::available_handler))
                            .route("/user/billing-mode", web::get().to(crate::payment::tenant_billing::get_my_billing_mode_handler))
                            .route("/user/billing-mode", web::put().to(crate::payment::tenant_billing::set_my_billing_mode_handler))
                            // The region a workspace's messaging assistant answers from
                            .route("/user/security-audit", web::get().to(crate::admin::security_audit::run_audit_handler))
                            .route("/user/security-audit/latest", web::get().to(crate::admin::security_audit::latest_audit_handler))
                            .route("/user/security-audit/latest", web::put().to(crate::admin::security_audit::save_audit_handler))
                            .route("/user/security-map", web::get().to(crate::admin::security_map::security_map_handler))
                            .route("/user/legal-details", web::get().to(crate::admin::legal_details::get_handler))
                            .route("/user/legal-details", web::put().to(crate::admin::legal_details::put_handler))
                            .route("/user/assistant-region", web::get().to(crate::admin::tenant_region::get_my_region_handler))
                            .route("/user/assistant-region", web::put().to(crate::admin::tenant_region::set_my_region_handler))
                            // Email: SMTP config admin + internal send endpoint + broadcast
                            .route("/admin/smtp-config", web::get().to(get_smtp_config_handler))
                            .route("/admin/smtp-config", web::put().to(update_smtp_config_handler))
                            .route("/internal/email/send", web::post().to(send_email_handler))
                            .route("/internal/email/unsubscribe", web::post().to(crate::email::unsubscribe::unsubscribe_handler))
                            .route("/internal/email/resubscribe", web::post().to(crate::email::unsubscribe::resubscribe_handler))
                            .route("/internal/email/consent/{email}", web::get().to(crate::email::unsubscribe::consent_handler))
                            .route("/internal/email/consent", web::put().to(crate::email::unsubscribe::set_consent_handler))
                            .route("/admin/broadcast/whats-new", web::post().to(broadcast_whats_new_handler))
                            .route("/internal/uploader-llm", web::get().to(crate::admin::model_config::internal_uploader_llm))
                            // Public AI config (no auth — internal network read for ai-uploader)
                            .route("/system/ai-config", web::get().to(get_ai_config_public))
                            // Tenant access verification
                            .route(
                                "/tenant/verify-access/{email}/{tenant_id}",
                                web::get().to(verify_tenant_access),
                            )
                            .route(
                                "/user/tenants/{email}",
                                web::get().to(list_user_tenants),
                            )
                            // MCP tool registry
                            .route("/mcp-tools/{tenant_id}", web::get().to(list_mcp_tools_handler))
                            .route("/mcp-tools/{tenant_id}/{tool_name}", web::get().to(get_mcp_tool_handler))
                            .route("/mcp-tools/{tenant_id}/{tool_name}", web::delete().to(delete_mcp_tool_handler))
                            // Tenant-facing registry (email-keyed; proxied by the gateway)
                            .route("/user/endpoint-switch", web::get().to(crate::mcp::tools::get_endpoint_switch_handler))
                            .route("/user/endpoint-switch", web::put().to(crate::mcp::tools::set_endpoint_switch_handler))
                            .route("/user/endpoint-identity", web::get().to(crate::mcp::tools::get_endpoint_identity_handler))
                            .route("/user/endpoint-identity", web::put().to(crate::mcp::tools::set_endpoint_identity_handler))
                            // A workspace's own AI usage (owner/admin only; no model)
                            .route("/user/tenant/usage", web::get().to(crate::api::tenant_llm_usage::tenant_usage))
                            .route("/user/tenant/usage/users", web::get().to(crate::api::tenant_llm_usage::tenant_usage_users))
                            .route("/user/mcp-tools", web::get().to(list_my_mcp_tools_handler))
                            .route("/user/mcp-tools/connection", web::put().to(crate::mcp::tools::set_my_tools_connection_handler))
                            .route("/user/mcp-tools/{tool_name}", web::delete().to(delete_my_mcp_tool_handler))
                            // MCP initialize instructions: tool summary + the tenant's own text
                            .route("/mcp-instructions/{tenant_id}", web::get().to(get_mcp_instructions_handler))
                            .route("/user/mcp-instructions", web::get().to(get_my_mcp_instructions_handler))
                            .route("/user/mcp-instructions", web::put().to(save_my_mcp_instructions_handler))
                            // Per-user downstream credentials
                            .route("/user/downstream-credentials", web::get().to(list_credentials_handler))
                            .route("/user/downstream-credentials", web::put().to(save_credential_handler))
                            .route("/user/downstream-credentials/{kind}", web::delete().to(delete_credential_handler))
                            .route("/internal/downstream-credential/{tenant_id}/{kind}", web::get().to(get_credential_secret_handler))
                            .route("/internal/downstream-credential/{tenant_id}/{kind}", web::put().to(crate::mcp::downstream_oauth::save_secret_handler))
                            .route("/internal/downstream-oauth/start", web::post().to(crate::mcp::downstream_oauth::start_handler))
                            .route("/internal/downstream-oauth/redeem", web::post().to(crate::mcp::downstream_oauth::redeem_handler))
                            // One-shot: seal secrets written before secret_box existed
                            .route("/internal/encrypt-legacy-secrets", web::post().to(encrypt_legacy_secrets_handler))
                            // Tenant identity providers (inbound OIDC)
                            .route("/internal/tenant-idp/{mcp_client_id}", web::get().to(get_tenant_idp_handler))
                            .route("/internal/idp-auth-request", web::post().to(remember_auth_request_handler))
                            .route("/internal/idp-auth-request/consume", web::post().to(consume_auth_request_handler))
                            // Single use for OAuth authorization codes
                            .route("/internal/oauth-code/redeem", web::post().to(crate::mcp::oauth_codes::redeem_code_handler))
                            // OAuth refresh: spend a refresh token, rotate its key chain
                            .route("/internal/oauth-token/rotate", web::post().to(crate::mcp::oauth_codes::rotate_handler))
                            .route("/user/tenant-idp", web::put().to(save_tenant_idp_handler))
                            // Messaging-channel identities: a phone or chat id ↔ an api0 person
                            .route("/user/channel-link-code", web::post().to(create_link_code_handler))
                            .route("/user/channel-identities", web::get().to(list_identities_handler))
                            .route("/user/channel-identities/{channel}/{external_id}", web::delete().to(unlink_identity_handler))
                            .route("/internal/channel-identities/redeem", web::post().to(redeem_handler))
                            .route("/internal/channel-identities/resolve", web::get().to(resolve_handler))
                            // Messaging channels: a tenant's bot on a platform
                            .route("/user/messaging-channels", web::put().to(register_channel_handler))
                            .route("/user/messaging-channels", web::get().to(list_channels_handler))
                            .route("/user/messaging-channels/{channel}", web::delete().to(delete_channel_handler))
                            .route("/user/channel-label", web::put().to(crate::mcp::messaging_channels::set_channel_label_handler))
                            .route("/user/channel-brand", web::get().to(crate::mcp::messaging_channels::get_channel_brand_handler))
                            .route("/user/channel-brand", web::put().to(crate::mcp::messaging_channels::set_channel_brand_handler))
                            .route("/internal/link-info/{reference}", web::get().to(crate::mcp::link_info::link_info_handler))
                            .route("/internal/messaging-channels/{channel}/{channel_ref}", web::get().to(channel_for_bridge_handler))
                            .route("/user/tenant-idp", web::delete().to(delete_tenant_idp_handler))
                            // Consumer key generation (B2B2C — internal, requires X-Internal-Secret)
                            .route("/consumer-keys", web::post().to(generate_consumer_key_handler))
                            // Self-service consumer keys (end-users, Firebase JWT auth)
                            .route("/consumer-keys/me", web::post().to(generate_self_service_key))
                            .route("/consumer-keys/me", web::get().to(list_self_service_keys))
                            // Provider discovery (public)
                            .route("/providers", web::get().to(list_providers_handler))
                            // Downstream auth (tenant-level)
                            .route("/user/downstream-auth", web::get().to(get_downstream_auth_handler))
                            .route("/user/downstream-auth", web::put().to(save_downstream_auth_handler))
                            .route("/user/downstream-auth", web::delete().to(delete_downstream_connection_handler))
                            .route("/user/tenant/name", web::put().to(update_tenant_name_handler))
                            .route("/user/signup-source", web::put().to(crate::api::signup_source::set_signup_source_handler))
                            .route("/user/workspace", web::post().to(crate::api::tenant_management::create_workspace))
                            .route("/user/tenant/active", web::put().to(set_active_tenant))
                            // Workspace membership (caller's active workspace)
                            .route("/user/tenant/members", web::get().to(tenant_members::list_members))
                            .route("/user/tenant/members/role", web::put().to(tenant_members::change_role))
                            .route("/user/tenant/members/remove", web::post().to(tenant_members::remove_member))
                            .route("/user/tenant/invites", web::post().to(tenant_members::invite))
                            .route("/user/tenant/invites/cancel", web::post().to(tenant_members::cancel_invite))
                            .route("/user/tenant/leave", web::post().to(tenant_members::leave))
                            // Internal: gateway uses tenant_id directly
                            .route("/tenant/downstream-auth/{tenant_id}", web::get().to(get_downstream_auth_by_id_handler))
                            // Per-provider OAuth client ID resolution
                            .route("/tenant/by-client-id/{client_id}", web::get().to(get_by_client_id_handler))
                            .route("/tenant/may-connect", web::get().to(may_connect_handler))
                            .route("/user/mcp-client-id", web::put().to(set_client_id_handler))
                            // Governance / stats: all MCP requests for the tenant
                            .route("/tenant/stats/{email}", web::get().to(get_tenant_stats))
                            // WhatsApp channel management (gateway-proxied, no re-auth)
                            .route("/whatsapp/channel", web::post().to(register_channel))
                            .route("/whatsapp/channel/{email}", web::get().to(get_channel))
                            .route("/whatsapp/channel/{email}", web::delete().to(delete_channel))
                            // WhatsApp bridge internal (X-Internal-Secret)
                            .route("/internal/whatsapp/channel/{phone_number_id}", web::get().to(lookup_channel_internal))
                            .route("/internal/whatsapp/channel/by-tenant/{tenant_id}", web::get().to(lookup_channel_by_tenant_internal))
                            .route("/internal/whatsapp/session/{tenant_id}/{customer_phone}", web::get().to(get_session))
                            .route("/internal/whatsapp/session/{tenant_id}/{customer_phone}", web::put().to(update_session))
                            .route("/internal/whatsapp/sessions/stale", web::delete().to(cleanup_stale_sessions))
                            // WhatsApp dead-letter queue
                            .route("/internal/whatsapp/failed-messages", web::post().to(insert_failed_message))
                            .route("/internal/whatsapp/failed-messages/{tenant_id}", web::get().to(list_failed_messages))
                            // Per-user, per-front-end preferences (X-Internal-Secret, gateway-proxied)
                            .route("/internal/user-prefs/{app}/{email}", web::get().to(get_user_prefs))
                            .route("/internal/user-prefs/{app}/{email}", web::put().to(put_user_prefs))
                            .route("/internal/user-prefs/{app}/{email}", web::patch().to(patch_user_prefs))
                            // User roles (X-Internal-Secret)
                            .route("/internal/user-role/{email}", web::get().to(get_user_role))
                            .route("/internal/user-role", web::put().to(set_user_role))
                            .route("/internal/user-roles", web::get().to(list_user_roles))
                            // Platform-wide connector configuration and activity
                            .route("/internal/connectors/overview", web::get().to(connectors_overview))
                            .route(
                                "/internal/connectors/{tenant_id}/messaging-channels",
                                web::get().to(messaging_channels_for_tenant),
                            )
                            .route(
                                "/internal/connectors/{tenant_id}/inbound",
                                web::get().to(tenant_inbound_handler),
                            )
                            .route("/internal/channel-inbound", web::post().to(record_inbound_handler))
                            // Platform-wide tenant configuration overview
                            .route(
                                "/internal/tenants/overview",
                                web::get().to(tenants_overview),
                            )
                            .route(
                                "/internal/tenants/{tenant_id}/config",
                                web::put().to(update_tenant_config),
                            )
                            .route(
                                "/internal/tenants/{tenant_id}/consumers",
                                web::post().to(add_consumers),
                            )
                            .route(
                                "/internal/tenants/{tenant_id}/members",
                                web::post().to(tenant_members::admin_add_member),
                            )
                            // Before {tenant_id}: actix matches in registration
                            // order, so a literal path must precede the pattern
                            // that would otherwise swallow it.
                            .route(
                                "/internal/tenants/prune-empty",
                                web::post().to(prune_empty_tenants),
                            )
                            .route(
                                "/internal/tenants/{tenant_id}",
                                web::delete().to(delete_tenant),
                            )
                            .route("/internal/user-role/{email}", web::delete().to(delete_user_role)),
                    )
            })
            .bind(addr)?
            .workers(1)
            .run()
            .await
        })
    })
    .await
    .expect("Actix system panicked");

    Ok(())
}
