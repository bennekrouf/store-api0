// src/main.rs

// api0-types structs are built with `..Default::default()` even when every
// field is set, so a field added there does not break this crate. Clippy calls
// that update needless; here it is the point.
#![allow(clippy::needless_update)]

mod admin;
mod api;
mod whatsapp;
mod email;
mod error_mail;
mod gateway_watch;
mod infra;
mod mcp;
mod payment;
mod user;

mod endpoint_store;
mod middleware;
mod http_server;

use infra::config::Config;
use infra::formatter::YamlFormatter;
use graflog::app_log;

use crate::endpoint_store::{
    generate_id_from_text, ApiGroup, ApiGroupWithEndpoints, ApiStorage, Endpoint, EndpointStore,
};
use graflog::LogOption;
use serde::Deserialize;
use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;


#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    dotenvy::dotenv().ok(); // Load .env file first

    if env::var("LOG_PATH_API0").is_err() {
        eprintln!("Error: LOG_PATH_API0 environment variable is required");
        std::process::exit(1);
    }

    let log_path = env::var("LOG_PATH_API0").unwrap_or_else(|_| "/var/log/api0.log".to_string());

    // Verbosity is a deployment decision, not a compile-time one. This used to be
    // hardcoded to Debug with `store=trace`, which meant production logged every
    // prepared SQL statement — including the whole schema on each restart — into
    // an unrotated file. Debug is what you want while working on the store, and
    // the wrong default for a service holding credentials.
    //
    //   API0_LOG_LEVEL = trace | debug | info (default) | warn | error
    let level = env::var("API0_LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let (level_option, crate_filter) = match level.trim().to_lowercase().as_str() {
        "trace" => (LogOption::Trace, "h2=info,store=trace"),
        "debug" => (LogOption::Debug, "h2=info,store=debug"),
        "warn" => (LogOption::Warn, "h2=warn,store=warn"),
        "error" => (LogOption::Error, "h2=error,store=error"),
        // Anything unrecognised lands here too: a typo should make the service
        // quieter, never more verbose.
        _ => (LogOption::Info, "h2=info,store=info,tokio_postgres=warn"),
    };

    // Also mails every error to ALERT_EMAIL, once the HTTP port is known below.
    error_mail::init_logging(&log_path, &[level_option, LogOption::Custom(crate_filter.to_string())]);
    ensure_database_url();

    app_log!(info, "Starting API Store service");
    app_log!(info, "Executable path: {:?}", env::current_exe());
    app_log!(info, "Working directory: {:?}", env::current_dir());

    // Resolve and load configuration - FAIL if not found
    let config_path = resolve_config_path().map_err(|e| {
        app_log!(error, "Configuration error: {}", e);
        e
    })?;

    app_log!(info, "Loading configuration from: {:?}", config_path);

    let config = Config::from_file(&config_path).map_err(|e| {
        app_log!(error, "Failed to parse configuration file: {}", e);
        format!("Configuration parse error: {}", e)
    })?;

    app_log!(info, "Successfully loaded configuration");

    let formatter_url = config.formatter_url();
    app_log!(info, "Using YAML formatter at: {}", formatter_url);

    let formatter = Arc::new(YamlFormatter::new(&formatter_url));

    // Resolve database path
    let database_url = get_database_url()?;
    let store = EndpointStore::new(&database_url).await.map_err(|e| {
        app_log!(error, "Failed to initialize database: {}", e);
        e
    })?;

    // Load default API groups from YAML if available
    if let Some(endpoints_config_path) = resolve_endpoints_config_path() {
        app_log!(
            info,
            "Loading endpoints configuration from: {:?}",
            endpoints_config_path
        );

        let config_content = match std::fs::read_to_string(&endpoints_config_path) {
            Ok(content) => content,
            Err(e) => {
                app_log!(
                    warn,
                    "Failed to load endpoints config: {}. Continuing without default endpoints.",
                    e
                );
                String::new()
            }
        };

        // Only process endpoints config if we successfully loaded it
        if !config_content.is_empty() {
            // Try parsing as the new ApiStorage format
            let _api_storage: ApiStorage = match serde_yaml::from_str(&config_content) {
                Ok(storage) => storage,
                Err(e) => {
                    // If parsing as new format fails, try to convert from old format
                    app_log!(
                        warn,
                        "Failed to parse config as new format: {}. Trying legacy format...",
                        e
                    );

                    // Try to parse as old format (endpoints list or wrapper)
                    let endpoints = match serde_yaml::from_str::<serde_json::Value>(&config_content)
                    {
                        Ok(value) => {
                            if let Some(_endpoints_array) = value.get("endpoints") {
                                // Parse as EndpointsWrapper
                                #[derive(Deserialize)]
                                struct EndpointsWrapper {
                                    endpoints: Vec<Endpoint>,
                                }
                                let wrapper: EndpointsWrapper =
                                    serde_yaml::from_str(&config_content)?;
                                wrapper.endpoints
                            } else {
                                // Parse as direct Vec<Endpoint>
                                let endpoints: Vec<Endpoint> =
                                    serde_yaml::from_str(&config_content)?;
                                endpoints
                            }
                        }
                        Err(e) => {
                            return Err(
                                format!("Failed to parse endpoints config file: {}", e).into()
                            );
                        }
                    };

                    // Group endpoints by base URL to create API groups
                    use std::collections::HashMap;
                    let mut groups_map: HashMap<String, Vec<Endpoint>> = HashMap::new();

                    for endpoint in endpoints {
                        groups_map
                            .entry(endpoint.base.clone())
                            .or_default()
                            .push(endpoint);
                    }

                    // Convert to ApiStorage format
                    let mut api_groups = Vec::new();

                    for (base, endpoints) in groups_map {
                        // Generate a name from the base URL
                        let domain = base
                            .split("://")
                            .nth(1)
                            .unwrap_or(&base)
                            .split('/')
                            .next()
                            .unwrap_or("API");

                        let name = if domain.contains("localhost") {
                            "Local API".to_string()
                        } else if domain.contains("example.com") {
                            "Example API".to_string()
                        } else {
                            format!("{} API", domain)
                        };

                        // Create group
                        let group_id = generate_id_from_text(&name);
                        let mut processed_endpoints = Vec::new();

                        // Process endpoints to set group_id
                        for mut endpoint in endpoints {
                            endpoint.group_id = group_id.clone();
                            processed_endpoints.push(endpoint);
                        }

                        // Create API group
                        let group = ApiGroup {
                            id: group_id,
                            name,
                            description: format!("APIs for {}", domain),
                            base,
                            tenant_id: "".to_string(),
                            forward_identity: None,
                            ..Default::default()
                        };

                        api_groups.push(ApiGroupWithEndpoints {
                            group,
                            endpoints: processed_endpoints,
                            ..Default::default()
                        });
                    }

                    ApiStorage { api_groups, ..Default::default() }
                }
            };

            app_log!(info, "Successfully processed endpoints configuration");
        }
    } else {
        app_log!(
            info,
            "No endpoints configuration file found, starting with empty configuration"
        );
    }

    // Wrap the store in an Arc for sharing between servers
    let store_arc = Arc::new(store);

    // ── Daily jobs: email engagement schedulers and retention cleanup ─────────
    {
        let sched_store = Arc::clone(&store_arc);
        tokio::spawn(async move {
            // Initial delay so DB migrations settle.
            tokio::time::sleep(std::time::Duration::from_secs(300)).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
            loop {
                interval.tick().await;
                run_engagement_schedulers(&sched_store).await;
                crate::admin::setup_reminder::send_due(&sched_store).await;
                crate::payment::subscription::send_come_back_reminders(&sched_store).await;
                crate::email::follow_up::send_due(&sched_store).await;
                crate::payment::subscription::ensure_free_plans(&sched_store).await;
                run_retention_cleanup(&sched_store).await;
            }
        });
    }

    // Get HTTP configuration
    let http_host = config.http_host().to_string();
    let http_port = config.http_port();
    error_mail::start("store", &format!("http://127.0.0.1:{}", http_port));
    gateway_watch::start(&format!("http://127.0.0.1:{}", http_port));

    // Clone for the HTTP server
    let http_formatter = Arc::clone(&formatter);
    let http_store = Arc::clone(&store_arc);

    // Validate database connection before starting servers
    if let Err(e) = http_store.health_check().await {
        app_log!(error, error = %e, "Database connection validation failed");
        std::process::exit(1);
    }

    app_log!(info, "Database connection validated successfully");

    // Everyone holds at least the free plan, from the first minute.
    {
        let store = Arc::clone(&store_arc);
        tokio::spawn(async move { crate::payment::subscription::ensure_free_plans(&store).await });
    }

    // Initialise Stripe payment service
    let stripe_key = config.stripe_secret_key();
    let payment_service = Arc::new(crate::payment::service::PaymentService::new(stripe_key));
    // Stripe in step with the plans on sale: their logos, and the portal's
    // plan switching. Retried after every plan save, so a failure here only waits.
    {
        let store = Arc::clone(&store_arc);
        let stripe = Arc::clone(&payment_service);
        tokio::spawn(async move {
            if let Err(e) = crate::payment::plans::sync_stripe(&store, &stripe).await {
                app_log!(error, error = %e, "Could not bring Stripe in step with the plans at start-up");
            }
        });
    }
    // Workspace plans: seats billed follow the member count; granted plans
    // start their next month.
    {
        let store = Arc::clone(&store_arc);
        let stripe = Arc::clone(&payment_service);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(120)).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(600));
            loop {
                interval.tick().await;
                crate::payment::workspace_plans::reconcile(&store, &stripe).await;
            }
        });
    }
    // Recommended models per region, from OpenRouter's public list: checked
    // every six hours, recomputed once a week.
    {
        let store = Arc::clone(&store_arc);
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(6 * 3600));
            loop {
                interval.tick().await;
                crate::admin::llm_recommendations::refresh_if_due(&store).await;
            }
        });
    }
    let http_payment_service = payment_service;

    // Start the HTTP server as a separate task
    {
        let store = Arc::clone(&store_arc);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
            loop {
                interval.tick().await;
                crate::admin::legal_details::retry_unsent(&store).await;
            }
        });
    }

    let http_handle = tokio::spawn(async move {
        app_log!(info, "Starting HTTP server on {}:{}", http_host, http_port);

        let firebase_project_id = std::env::var("FIREBASE_PROJECT_ID")
            .unwrap_or_else(|_| "semantic-27923".to_string());

        if let Err(e) = http_server::start_http_server(
            http_store,
            http_formatter,
            http_payment_service,
            firebase_project_id,
            &http_host,
            http_port,
        )
        .await
        {
            app_log!(error, "HTTP server error: {}", e);
        }
    });

    // Create a shutdown signal
    let shutdown = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to listen for CTRL+C");
        app_log!(info, "Received CTRL+C, shutting down all servers");
    };

    app_log!(info, "All services started successfully");

    // Wait for the server to finish or for the shutdown signal
    tokio::select! {
        _ = http_handle => app_log!(info, "HTTP server has shut down"),
        _ = shutdown => app_log!(info, "Shutdown signal received"),
    }

    app_log!(info, "Application shutting down");
    Ok(())
}

/// How long a WhatsApp message that could not be processed is kept for
/// diagnosis. The privacy policy on api0.ai states this number.
const FAILED_MESSAGE_RETENTION_DAYS: i32 = 90;

/// Deletes data whose retention period is over. Runs once a day with the
/// engagement schedulers. (WhatsApp conversation history is cleaned up by the
/// bridge itself, after 30 days without activity.)
async fn run_retention_cleanup(store: &Arc<EndpointStore>) {
    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => { app_log!(error, "[retention] DB connect failed: {}", e); return; }
    };
    match client.execute(
        "DELETE FROM whatsapp_failed_messages WHERE created_at < NOW() - make_interval(days => $1)",
        &[&FAILED_MESSAGE_RETENTION_DAYS],
    ).await {
        Ok(n) => app_log!(info, deleted = %n, days = %FAILED_MESSAGE_RETENTION_DAYS, "[retention] Deleted old failed WhatsApp messages"),
        Err(e) => app_log!(error, "[retention] Could not delete old failed WhatsApp messages: {}", e),
    }
}

async fn run_engagement_schedulers(store: &Arc<EndpointStore>) {
    use crate::email::{send_async, EmailKind};
    use chrono::Utc;

    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(e) => { app_log!(error, "[scheduler] DB connect failed: {}", e); return; }
    };

    // ── Nudge: signed up > 1 day ago, zero tool calls, not yet nudged ────────
    // A day, not a week: by day 7 someone who signed up and stalled has
    // forgotten what they came for. Whether the workspace has tools decides
    // what the email asks them to do next.
    let nudge_cutoff = Utc::now() - chrono::Duration::days(1);
    let nudge_rows = client.query(
        r#"SELECT up.email, t.credit_balance,
                  EXISTS (SELECT 1 FROM mcp_tools m WHERE m.tenant_id = t.id) AS has_tools
           FROM user_preferences up
           JOIN tenants t ON up.default_tenant_id = t.id
           WHERE t.created_at < $1
             AND t.first_call_at IS NULL
             AND t.nudge_sent_at IS NULL
             AND up.email IS NOT NULL"#,
        &[&nudge_cutoff],
    ).await.unwrap_or_default();

    app_log!(info, "[scheduler] Nudge candidates: {}", nudge_rows.len());
    for row in &nudge_rows {
        let email: &str    = row.get(0);
        let credits: i64   = row.get(1);
        let has_tools: bool = row.get(2);
        app_log!(info, "[scheduler] Nudge {} credits={} has_tools={}", email, credits, has_tools);
        send_async(Arc::clone(store), email.to_string(), EmailKind::Nudge { has_tools, credits });
        let _ = client.execute(
            "UPDATE tenants SET nudge_sent_at = NOW() FROM user_preferences up WHERE up.default_tenant_id = tenants.id AND up.email = $1",
            &[&email],
        ).await;
    }

    // ── Follow-up: nudged > 4 days ago, still no tool call ───────────────────
    // Once, from the founder: a reply is a conversation about what they wanted.
    let followup_cutoff = Utc::now() - chrono::Duration::days(4);
    let followup_rows = client.query(
        r#"SELECT up.email
           FROM user_preferences up
           JOIN tenants t ON up.default_tenant_id = t.id
           WHERE t.nudge_sent_at < $1
             -- Only recent nudges: accounts nudged long before this email
             -- existed are not followed up out of the blue.
             AND t.nudge_sent_at > NOW() - INTERVAL '14 days'
             AND t.first_call_at IS NULL
             AND t.nudge_followup_sent_at IS NULL
             AND up.email IS NOT NULL"#,
        &[&followup_cutoff],
    ).await.unwrap_or_default();

    app_log!(info, "[scheduler] Nudge follow-up candidates: {}", followup_rows.len());
    for row in &followup_rows {
        let email: &str = row.get(0);
        send_async(Arc::clone(store), email.to_string(), EmailKind::NudgeFollowUp);
        let _ = client.execute(
            "UPDATE tenants SET nudge_followup_sent_at = NOW() FROM user_preferences up WHERE up.default_tenant_id = tenants.id AND up.email = $1",
            &[&email],
        ).await;
    }

    // ── Win-back: last call > 30 days ago (or no call + created > 30 days), not yet emailed ─
    let wb_cutoff = Utc::now() - chrono::Duration::days(30);
    let wb_rows = client.query(
        r#"SELECT up.email, t.name
           FROM user_preferences up
           JOIN tenants t ON up.default_tenant_id = t.id
           WHERE COALESCE(t.first_call_at, t.created_at) < $1
             AND t.winback_sent_at IS NULL
             AND up.email IS NOT NULL"#,
        &[&wb_cutoff],
    ).await.unwrap_or_default();

    app_log!(info, "[scheduler] Win-back candidates: {}", wb_rows.len());
    for row in &wb_rows {
        let email: &str = row.get(0);
        let name: &str  = row.get(1);
        send_async(Arc::clone(store), email.to_string(), EmailKind::WinBack {
            name: name.to_string(),
        });
        let _ = client.execute(
            "UPDATE tenants SET winback_sent_at = NOW() FROM user_preferences up WHERE up.default_tenant_id = tenants.id AND up.email = $1",
            &[&email],
        ).await;
    }

    // ── Monthly digest: send on the 1st of each month ────────────────────────
    let today = Utc::now();
    if today.format("%d").to_string() == "01" {
        let month_label = today.format("%B %Y").to_string();
        let month_start = today - chrono::Duration::days(32); // safely covers last full month

        let users = client.query(
            "SELECT DISTINCT email FROM api_usage_logs WHERE timestamp > $1 AND email IS NOT NULL",
            &[&month_start],
        ).await.unwrap_or_default();

        app_log!(info, "[scheduler] Monthly digest: {} active users for {}", users.len(), month_label);

        for user_row in &users {
            let email: &str = user_row.get(0);

            let stats = client.query_one(
                "SELECT COUNT(*)::bigint, COALESCE(SUM(total_tokens / 50), 0)::bigint FROM api_usage_logs WHERE email = $1 AND timestamp > $2",
                &[&email, &month_start],
            ).await;

            let (total_calls, credits_spent): (i64, i64) = stats
                .map(|r| (r.get(0), r.get(1)))
                .unwrap_or((0, 0));

            let top_rows = client.query(
                "SELECT endpoint_path, COUNT(*) as cnt FROM api_usage_logs WHERE email = $1 AND timestamp > $2 GROUP BY endpoint_path ORDER BY cnt DESC LIMIT 3",
                &[&email, &month_start],
            ).await.unwrap_or_default();

            let top_endpoints: Vec<String> = top_rows.iter()
                .map(|r| r.get::<_, String>(0))
                .collect();

            send_async(Arc::clone(store), email.to_string(), EmailKind::MonthlyDigest {
                month:          month_label.clone(),
                total_calls,
                credits_spent,
                top_endpoints,
            });
        }
    }
}

fn ensure_database_url() {
    if dotenvy::dotenv().is_err() {
        // .env file not found, that's okay
    }

    if std::env::var("DATABASE_URL").is_err() {
        app_log!(
            error,
            "FATAL: DATABASE_URL environment variable is required"
        );
        std::process::exit(1);
    }
}

fn resolve_config_path() -> Result<PathBuf, Box<dyn Error + Send + Sync>> {
    // Try environment variable first
    if let Ok(config_path) = env::var("CONFIG_PATH") {
        let path = PathBuf::from(&config_path);
        if path.exists() {
            app_log!(info, "Found config at CONFIG_PATH: {}", config_path);
            return Ok(path);
        } else {
            return Err(
                format!("CONFIG_PATH specified but file not found: {}", config_path).into(),
            );
        }
    }

    // Get the directory where the executable is located
    let exe_path =
        env::current_exe().map_err(|e| format!("Failed to get executable path: {}", e))?;

    let exe_dir = exe_path
        .parent()
        .ok_or("Failed to get executable directory")?;

    // Try different possible locations relative to exe
    let possible_paths = vec![
        exe_dir.join("config.yaml"), // Same dir as exe
        exe_dir.parent().unwrap_or(exe_dir).join("config.yaml"), // Parent dir
        exe_dir.join("..").join("config.yaml"), // Explicit parent
        PathBuf::from("/opt/api0/store/config.yaml"), // Absolute fallback
        PathBuf::from("./config.yaml"), // Current working dir
    ];

    for path in possible_paths {
        let canonical_path = path.canonicalize().unwrap_or(path.clone());
        app_log!(debug, "Checking config path: {:?}", canonical_path);
        if canonical_path.exists() {
            app_log!(info, "Found config at: {:?}", canonical_path);
            return Ok(canonical_path);
        }
    }

    Err("config.yaml not found in any expected location. Please set CONFIG_PATH environment variable or place config.yaml in the executable directory.".into())
}

fn get_database_url() -> Result<String, Box<dyn Error + Send + Sync>> {
    // Try environment variable first
    if let Ok(db_url) = env::var("DATABASE_URL") {
        app_log!(info, "Using DATABASE_URL from environment: {}", db_url);
        return Ok(db_url);
    }

    // Fallback to default if DATABASE_URL not set
    let default_url =
        "postgresql://api_store_dev_user:strong_password_1@localhost:5433/api-store-dev";
    app_log!(warn, "DATABASE_URL not set, using default: {}", default_url);
    Ok(default_url.to_string())
}

fn resolve_endpoints_config_path() -> Option<PathBuf> {
    // Try environment variable first
    if let Ok(config_path) = env::var("ENDPOINTS_CONFIG_PATH") {
        let path = PathBuf::from(&config_path);
        if path.exists() {
            app_log!(
                info,
                "Found endpoints config at ENDPOINTS_CONFIG_PATH: {}",
                config_path
            );
            return Some(path);
        } else {
            app_log!(
                warn,
                "ENDPOINTS_CONFIG_PATH specified but file not found: {}",
                config_path
            );
            return None;
        }
    }

    // Get the directory where the executable is located
    let exe_path = env::current_exe().ok()?;
    let exe_dir = exe_path.parent()?;

    // Try different possible locations
    let possible_paths = vec![
        exe_dir.join("endpoints.yaml"),
        exe_dir.parent()?.join("endpoints.yaml"),
        PathBuf::from("/opt/api0/endpoints.yaml"),
        PathBuf::from("./endpoints.yaml"),
    ];

    for path in possible_paths {
        if path.exists() {
            app_log!(info, "Found endpoints config at: {:?}", path);
            return Some(path);
        }
    }

    app_log!(
        info,
        "No endpoints.yaml found, will use empty default configuration"
    );
    None
}
