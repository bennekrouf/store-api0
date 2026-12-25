// src/endpoint_store/mcp_tools_management.rs
//
// CRUD for the mcp_tools table.
// Called by mcp_tools_handler (HTTP) and the gateway via /api/mcp-tools/* endpoints.

use crate::app_log;
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::downstream_auth_management::{normalize_connection, DEFAULT_CONNECTION};
use crate::endpoint_store::{ApiGroupWithEndpoints, EndpointStore, StoreError};
use crate::infra::secret_box::{self, SecretContext};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use slug::slugify;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpTool {
    pub id: String,
    pub tenant_id: String,
    pub tool_name: String,
    pub backend_url: String,
    pub description: String,
    pub input_schema: String, // JSON Schema as text
    /// api0 credit cost per call.
    /// `None`  → tool belongs to an external provider that manages its own billing;
    ///           the gateway will NOT check or deduct api0 credits.
    /// `Some(n)` → deduct n api0 credits on each successful call.
    pub cost_credits: Option<i64>,
    pub timeout_ms: i32,
    /// When Some("GET"|"POST"|…) the gateway does REST passthrough.
    /// When None the backend is expected to speak native MCP format.
    pub http_verb: Option<String>,
    // ── Request shaping ──────────────────────────────────────────────────────
    // What a tool needs to front an API that does not accept the MCP arguments
    // object as-is — a third-party cloud API, most of the time.
    /// Request Content-Type. None → application/json.
    pub content_type: Option<String>,
    /// JSON template rendered against the call arguments. None → send the
    /// arguments verbatim.
    pub body_template: Option<String>,
    /// Constant headers for this tool, as a JSON object.
    pub static_headers: Option<serde_json::Value>,
    /// Whether api0's identity headers travel with the call. False for tools
    /// pointed at a third-party API.
    pub forward_identity: bool,
    /// The tenant connection whose credential this tool's calls carry.
    /// None → the tenant's default connection.
    pub connection: Option<String>,
    /// The fields of a JSON answer the gateway hands back, by key name at any
    /// depth. None → the whole answer (gateway: api/tool_result.rs).
    pub response_fields: Option<Vec<String>>,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Deserialize)]
pub struct UpsertMcpToolRequest {
    pub tool_name: String,
    pub backend_url: String,
    pub description: Option<String>,
    pub input_schema: Option<String>,
    pub cost_credits: Option<i64>,
    pub timeout_ms: Option<i32>,
    /// REST verb for endpoint-imported tools. None = native MCP backend.
    pub http_verb: Option<String>,
    /// Request Content-Type. Omitted → application/json.
    pub content_type: Option<String>,
    /// JSON body template. Omitted → the arguments are sent verbatim.
    pub body_template: Option<String>,
    /// Constant headers, as a JSON object.
    pub static_headers: Option<serde_json::Value>,
    /// Omitted → true, which keeps every existing first-party tool unchanged.
    pub forward_identity: Option<bool>,
    /// Which tenant connection the tool authenticates through.
    /// Omitted → unchanged (the default for a new tool); "" or "default" → the
    /// tenant default. Omitted means unchanged so that re-importing endpoints
    /// keeps the connection an owner assigned to an imported tool.
    #[serde(default)]
    pub connection: Option<String>,
    /// Fields of the answer to keep. Omitted or empty → the whole answer.
    #[serde(default)]
    pub response_fields: Option<Vec<String>>,
}

/// The stored value for a requested connection: NULL for the default.
fn connection_column(requested: &str) -> Result<Option<String>, StoreError> {
    let name = normalize_connection(Some(requested))?;
    Ok(if name == DEFAULT_CONNECTION { None } else { Some(name) })
}

pub async fn upsert_mcp_tool(
    store: &EndpointStore,
    tenant_id: &str,
    req: &UpsertMcpToolRequest,
) -> Result<McpTool, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;
    let now = Utc::now();
    let id = Uuid::new_v4().to_string();

    let description = req.description.as_deref().unwrap_or("");
    let input_schema = req
        .input_schema
        .as_deref()
        .unwrap_or(r#"{"type":"object","properties":{}}"#);
    let cost_credits = req.cost_credits.unwrap_or(1);
    let timeout_ms = req.timeout_ms.unwrap_or(30000);

    // INSERT ... ON CONFLICT(tenant_id, tool_name) DO UPDATE
    let http_verb = req.http_verb.as_deref().map(|v| v.to_uppercase());
    // A new tool that states nothing forwards identity only to a first-party
    // host; an update that states nothing keeps what the tool has.
    let forward_identity = crate::endpoint_store::carried_settings::new_forward_identity(
        req.forward_identity,
        &req.backend_url,
    );
    let forward_given = req.forward_identity.is_some();

    // static_headers can carry an API key, so it is sealed like any other
    // secret. The plaintext column stays NULL from here on.
    let static_headers_enc = match req.static_headers.as_ref().filter(|v| !v.is_null()) {
        Some(v) => Some(
            secret_box::seal(&v.to_string(), &SecretContext { tenant_id, purpose: "static_headers" })
                .map_err(|e| StoreError::InvalidInput(format!("could not store static_headers: {}", e)))?,
        ),
        None => None,
    };
    let no_headers: Option<serde_json::Value> = None;

    let connection_given = req.connection.is_some();
    let response_fields = clean_response_fields(req.response_fields.as_deref());
    let connection = match req.connection.as_deref() {
        Some(c) => connection_column(c)?,
        None => None,
    };

    // A body template that is not valid JSON would only fail later, inside the
    // gateway, on a call the caller can no longer connect to this write.
    if let Some(raw) = req.body_template.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Err(e) = serde_json::from_str::<serde_json::Value>(raw) {
            return Err(StoreError::InvalidInput(format!(
                "body_template is not valid JSON: {}",
                e
            )));
        }
    }

    let row = client
        .query_one(
            "INSERT INTO mcp_tools
                (id, tenant_id, tool_name, backend_url, description,
                 input_schema, cost_credits, timeout_ms, http_verb,
                 content_type, body_template, static_headers, forward_identity,
                 is_active, created_at, updated_at, static_headers_enc,
                 connection_name, response_fields)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                     true, $14, $14, $15, $16, $18)
             ON CONFLICT (tenant_id, tool_name) DO UPDATE SET
                backend_url      = EXCLUDED.backend_url,
                description      = EXCLUDED.description,
                input_schema     = EXCLUDED.input_schema,
                cost_credits     = EXCLUDED.cost_credits,
                timeout_ms       = EXCLUDED.timeout_ms,
                http_verb        = EXCLUDED.http_verb,
                content_type     = EXCLUDED.content_type,
                body_template    = EXCLUDED.body_template,
                static_headers     = EXCLUDED.static_headers,
                static_headers_enc = EXCLUDED.static_headers_enc,
                forward_identity = CASE WHEN $19 THEN EXCLUDED.forward_identity
                                        ELSE mcp_tools.forward_identity END,
                response_fields  = EXCLUDED.response_fields,
                connection_name  = CASE WHEN $17 THEN EXCLUDED.connection_name
                                        ELSE mcp_tools.connection_name END,
                is_active        = true,
                updated_at       = EXCLUDED.updated_at
             RETURNING id, tenant_id, tool_name, backend_url, description,
                       input_schema, cost_credits, timeout_ms, http_verb,
                       content_type, body_template, static_headers,
                       forward_identity, is_active, created_at, updated_at,
                       NULL::bytea, connection_name, response_fields",
            &[
                &id as &(dyn tokio_postgres::types::ToSql + Sync),
                &tenant_id as &(dyn tokio_postgres::types::ToSql + Sync),
                &req.tool_name as &(dyn tokio_postgres::types::ToSql + Sync),
                &req.backend_url as &(dyn tokio_postgres::types::ToSql + Sync),
                &description as &(dyn tokio_postgres::types::ToSql + Sync),
                &input_schema as &(dyn tokio_postgres::types::ToSql + Sync),
                &cost_credits as &(dyn tokio_postgres::types::ToSql + Sync),
                &timeout_ms as &(dyn tokio_postgres::types::ToSql + Sync),
                &http_verb as &(dyn tokio_postgres::types::ToSql + Sync),
                &req.content_type as &(dyn tokio_postgres::types::ToSql + Sync),
                &req.body_template as &(dyn tokio_postgres::types::ToSql + Sync),
                &no_headers as &(dyn tokio_postgres::types::ToSql + Sync),
                &forward_identity as &(dyn tokio_postgres::types::ToSql + Sync),
                &now as &(dyn tokio_postgres::types::ToSql + Sync),
                &static_headers_enc as &(dyn tokio_postgres::types::ToSql + Sync),
                &connection as &(dyn tokio_postgres::types::ToSql + Sync),
                &connection_given as &(dyn tokio_postgres::types::ToSql + Sync),
                &response_fields as &(dyn tokio_postgres::types::ToSql + Sync),
                &forward_given as &(dyn tokio_postgres::types::ToSql + Sync),
            ],
        )
        .await
        .to_store_error()?;

    app_log!(
        info,
        tenant_id = %tenant_id,
        tool_name = %req.tool_name,
        "Upserted MCP tool"
    );

    // The row holds a NULL plaintext column now; echo back what was submitted.
    let mut tool = row_to_tool(row);
    tool.static_headers = req.static_headers.clone();
    Ok(tool)
}

pub async fn list_mcp_tools(
    store: &EndpointStore,
    tenant_id: &str,
    user_email: Option<&str>,
) -> Result<Vec<McpTool>, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;

    // 1. Fetch explicit tools from mcp_tools table
    let explicit_rows = client
        .query(
            "SELECT id, tenant_id, tool_name, backend_url, description,
                    input_schema, cost_credits, timeout_ms, http_verb,
                    content_type, body_template, static_headers,
                    forward_identity, is_active, created_at, updated_at,
                    static_headers_enc, connection_name, response_fields
             FROM mcp_tools
             WHERE tenant_id = $1 AND is_active = true
             ORDER BY tool_name",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    let mut all_tools: Vec<McpTool> = explicit_rows.into_iter().map(row_to_tool).collect();

    // 2. Endpoint-derived tools for this tenant
    // Endpoint groups belonging to *this* tenant, and only this tenant.
    //
    // This used to be `WHERE g.tenant_id = $1 OR ug.email = $2`, so any group
    // ever shared with the caller appeared in every namespace they connected
    // through. Someone belonging to two tenants saw both tenants' tools in
    // whichever connector they opened — and worse, calling one of the strays ran
    // it under *this* namespace's downstream auth, which for a per-user tenant
    // means sending their personal token to a service it was never issued for.
    //
    // Visibility is the tenant, full stop. Who may see which of a tenant's own
    // groups is a question for that tenant, not for the namespace boundary.
    let endpoint_rows = client
        .query(
            "SELECT g.name, e.text, e.description, e.suggested_sentence, e.verb, e.base, g.base, e.path, e.id,
                    e.content_type, e.body_template, e.forward_identity, e.response_fields
             FROM api_groups g
             JOIN endpoints e ON g.id = e.group_id
             WHERE g.tenant_id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    app_log!(debug, tenant_id = %tenant_id, user_email = ?user_email, endpoint_count = endpoint_rows.len(), "Fetched endpoints for MCP tool mapping");

    for row in endpoint_rows {
        let group_name: String = row.get(0);
        let endpoint_text: String = row.get(1);
        let endpoint_desc: String = row.get(2);
        let suggested: String = row.get(3);
        let verb: String = row.get(4);
        let e_base: String = row.get(5);
        let g_base: String = row.get(6);
        let path: String = row.get(7);
        let endpoint_id: String = row.get(8);
        let content_type: Option<String> = row.get(9);
        let body_template: Option<String> = row.get(10);
        let forward_identity: Option<bool> = row.get(11);
        let response_fields: Option<Vec<String>> = row.get(12);

        let raw_name = format!("{} {}", group_name, endpoint_text);
        let tool_name = slugify(&raw_name);
        if tool_name.is_empty() { continue; }

        // Skip if a tool with this name already exists (explicit tools take precedence)
        if all_tools.iter().any(|t| t.tool_name == tool_name) {
            continue;
        }

        let base = if e_base.is_empty() { &g_base } else { &e_base };
        let backend_url = format!("{}{}", base.trim_end_matches('/'), path);
        
        let description = [endpoint_desc.as_str(), suggested.as_str(), endpoint_text.as_str()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();

        // Parameters: we need another query if we want full schemas.
        // For 'list_mcp_tools', we'll fetch them. (In a real high-load scenario we'd join, but this is cleaner).
        let param_rows = client.query(
            "SELECT name, description, required FROM parameters WHERE endpoint_id = $1",
            &[&endpoint_id]
        ).await.to_store_error()?;
        
        let mut params = Vec::new();
        for pr in param_rows {
            params.push(crate::endpoint_store::models::Parameter {
                name: pr.get(0),
                description: pr.get(1),
                required: pr.get::<_, bool>(2).to_string(),
                alternatives: vec![], // skipped for speed in list
                ..Default::default()
            });
        }
        
        let input_schema = build_input_schema(&params);

        all_tools.push(McpTool {
            id: format!("virtual-{}", endpoint_id),
            tenant_id: tenant_id.to_string(),
            tool_name,
            backend_url,
            description,
            input_schema,
            // Virtual (endpoint-imported) tools belong to an external provider
            // that manages its own billing. Set None so the gateway never checks
            // or deducts api0 credits for these calls.
            cost_credits: None,
            timeout_ms: 30000,
            http_verb: Some(verb.to_uppercase()),
            // Arguments go over as-is unless the endpoint declared a body
            // template, and the identity headers travel only when the endpoint
            // did not opt out. NULL means true, as it always did.
            content_type,
            body_template,
            static_headers: None,
            forward_identity: forward_identity.unwrap_or(true),
            connection: None,
            response_fields: clean_response_fields(response_fields.as_deref()),
            is_active: true,
            created_at: Utc::now().to_rfc3339(),
            updated_at: Utc::now().to_rfc3339(),
        });
    }

    // The kill switch: a tool a workspace admin switched off is not listed, on any
    // channel. Read on every call, so a change applies to the next request.
    let switches = crate::endpoint_store::kill_switch::load(store, tenant_id).await?;
    all_tools.retain(|t| switches.disabled(&t.tool_name).is_none());

    Ok(all_tools)
}

pub async fn get_mcp_tool(
    store: &EndpointStore,
    tenant_id: &str,
    tool_name: &str,
    // Retained for logging and for callers' signatures. It deliberately does not
    // widen what is visible: see the note on the endpoint query below.
    user_email: Option<&str>,
) -> Result<Option<McpTool>, StoreError> {
    let _ = user_email;

    // The kill switch comes first: a tool that is off is refused with a reason,
    // never reported missing, and never reaches its backend.
    let switches = crate::endpoint_store::kill_switch::load(store, tenant_id).await?;
    if let Some(d) = switches.disabled(tool_name) {
        return Err(StoreError::ToolDisabled(d.to_json().to_string()));
    }

    let client = store.get_conn(Some(tenant_id)).await?;

    // 1. Check explicit tools
    let row = client
        .query_opt(
            "SELECT id, tenant_id, tool_name, backend_url, description,
                    input_schema, cost_credits, timeout_ms, http_verb,
                    content_type, body_template, static_headers,
                    forward_identity, is_active, created_at, updated_at,
                    static_headers_enc, connection_name, response_fields
             FROM mcp_tools
             WHERE tenant_id = $1 AND tool_name = $2 AND is_active = true",
            &[&tenant_id, &tool_name],
        )
        .await
        .to_store_error()?;

    if let Some(r) = row {
        return Ok(Some(row_to_tool(r)));
    }

    // 2. Check virtual tools (endpoints)
    // Endpoint groups belonging to *this* tenant, and only this tenant.
    //
    // This used to be `WHERE g.tenant_id = $1 OR ug.email = $2`, so any group
    // ever shared with the caller appeared in every namespace they connected
    // through. Someone belonging to two tenants saw both tenants' tools in
    // whichever connector they opened — and worse, calling one of the strays ran
    // it under *this* namespace's downstream auth, which for a per-user tenant
    // means sending their personal token to a service it was never issued for.
    //
    // Visibility is the tenant, full stop. Who may see which of a tenant's own
    // groups is a question for that tenant, not for the namespace boundary.
    let endpoint_rows = client
        .query(
            "SELECT g.name, e.text, e.description, e.suggested_sentence, e.verb, e.base, g.base, e.path, e.id,
                    e.content_type, e.body_template, e.forward_identity, e.response_fields
             FROM api_groups g
             JOIN endpoints e ON g.id = e.group_id
             WHERE g.tenant_id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    for row in endpoint_rows {
        let group_name: String = row.get(0);
        let endpoint_text: String = row.get(1);
        
        let raw_name = format!("{} {}", group_name, endpoint_text);
        if slugify(&raw_name) == tool_name {
            let endpoint_desc: String = row.get(2);
            let suggested: String = row.get(3);
            let verb: String = row.get(4);
            let e_base: String = row.get(5);
            let g_base: String = row.get(6);
            let path: String = row.get(7);
            let endpoint_id: String = row.get(8);
            let content_type: Option<String> = row.get(9);
            let body_template: Option<String> = row.get(10);
            let forward_identity: Option<bool> = row.get(11);
            let response_fields: Option<Vec<String>> = row.get(12);

            let base = if e_base.is_empty() { &g_base } else { &e_base };
            let backend_url = format!("{}{}", base.trim_end_matches('/'), path);
            
            let description = [endpoint_desc.as_str(), suggested.as_str(), endpoint_text.as_str()]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string();

            let param_rows = client.query(
                "SELECT name, description, required FROM parameters WHERE endpoint_id = $1",
                &[&endpoint_id]
            ).await.to_store_error()?;
            
            let mut params = Vec::new();
            for pr in param_rows {
                params.push(crate::endpoint_store::models::Parameter {
                    name: pr.get(0),
                    description: pr.get(1),
                    required: pr.get::<_, bool>(2).to_string(),
                    alternatives: vec![],
                    ..Default::default()
                });
            }
            
            let input_schema = build_input_schema(&params);

            return Ok(Some(McpTool {
                id: format!("virtual-{}", endpoint_id),
                tenant_id: tenant_id.to_string(),
                tool_name: tool_name.to_string(),
                backend_url,
                description,
                input_schema,
                // Virtual (endpoint-imported) tools — no api0 billing.
                cost_credits: None,
                timeout_ms: 30000,
                http_verb: Some(verb.to_uppercase()),
                content_type,
                body_template,
                static_headers: None,
                forward_identity: forward_identity.unwrap_or(true),
                connection: None,
                response_fields: clean_response_fields(response_fields.as_deref()),
                is_active: true,
                created_at: Utc::now().to_rfc3339(),
                updated_at: Utc::now().to_rfc3339(),
            }));
        }
    }

    Ok(None)
}

pub async fn delete_mcp_tool(
    store: &EndpointStore,
    tenant_id: &str,
    tool_name: &str,
) -> Result<bool, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;

    let n = client
        .execute(
            "UPDATE mcp_tools SET is_active = false, updated_at = NOW()
             WHERE tenant_id = $1 AND tool_name = $2",
            &[&tenant_id, &tool_name],
        )
        .await
        .to_store_error()?;

    Ok(n > 0)
}

/// Point some of a tenant's tools at a connection, changing nothing else.
///
/// Separate from the upsert, which rewrites every field of the tool. Assigning
/// a connection must change nothing else.
///
/// `connection` "" or "default" → the tenant default. Returns how many tools
/// were changed; names that match no active tool are ignored.
pub async fn set_tools_connection(
    store: &EndpointStore,
    tenant_id: &str,
    tool_names: &[String],
    connection: &str,
) -> Result<u64, StoreError> {
    let connection = connection_column(connection)?;
    let client = store.get_conn(Some(tenant_id)).await?;

    let n = client
        .execute(
            "UPDATE mcp_tools SET connection_name = $3, updated_at = NOW()
             WHERE tenant_id = $1 AND tool_name = ANY($2) AND is_active",
            &[&tenant_id, &tool_names, &connection],
        )
        .await
        .to_store_error()?;

    app_log!(info, tenant_id = %tenant_id, connection = ?connection, tools = n, "Assigned tools to a connection");
    Ok(n)
}

// ── Sync: imported endpoints → mcp_tools ─────────────────────────────────────

/// Called after every successful endpoint import.
/// Each endpoint in every group is upserted into `mcp_tools` so it appears
/// automatically in `tools/list` without any extra configuration.
///
/// Mapping:
///   tool_name    = slug("{group_name} {endpoint_text}")
///   backend_url  = endpoint.base + endpoint.path
///   description  = endpoint.description || suggested_sentence || text
///   input_schema = JSON Schema built from endpoint.parameters
///   http_verb    = endpoint.verb  (GET/POST/… — gateway will do REST passthrough)
///   cost_credits = 1 (default, can be changed via the management API later)
pub async fn sync_endpoints_as_mcp_tools(
    store: &EndpointStore,
    tenant_id: &str,
    groups: &[ApiGroupWithEndpoints],
) -> Result<usize, StoreError> {
    let mut count = 0usize;
    // Every tool the tenant's endpoints call for, whether or not its write below
    // succeeds: one failed write must not switch off a tool that is still meant
    // to exist.
    let mut expected: Vec<String> = Vec::new();

    for group in groups {
        for endpoint in &group.endpoints {
            // ── tool_name ─────────────────────────────────────────────────────
            let raw_name = format!("{} {}", group.group.name, endpoint.text);
            let tool_name = slugify(&raw_name);
            if tool_name.is_empty() {
                continue;
            }
            expected.push(tool_name.clone());

            // ── backend_url ───────────────────────────────────────────────────
            let base = if endpoint.base.is_empty() {
                &group.group.base
            } else {
                &endpoint.base
            };
            let backend_url = format!("{}{}", base.trim_end_matches('/'), endpoint.path);
            if backend_url.trim_matches('/').is_empty() {
                continue;
            }

            // ── description ───────────────────────────────────────────────────
            let description = [
                endpoint.description.as_str(),
                endpoint.suggested_sentence.as_str(),
                endpoint.text.as_str(),
            ]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_string();

            // ── input_schema (JSON Schema from parameters) ────────────────────
            let input_schema = build_input_schema(&endpoint.parameters);

            let req = UpsertMcpToolRequest {
                tool_name,
                backend_url,
                description: Some(description),
                input_schema: Some(input_schema),
                // Endpoint-imported tools belong to external providers — no api0 billing.
                // Providers manage their own credits downstream.
                cost_credits: None,
                timeout_ms: Some(30_000),
                http_verb: Some(endpoint.verb.to_uppercase()),
                // Carried from the uploaded endpoint: this is what lets a spec
                // describe a JSON Patch body rather than a flat JSON object.
                content_type: endpoint.content_type.clone(),
                body_template: endpoint.body_template.clone(),
                static_headers: None,
                // NULL means true — the historical behaviour for first-party backends.
                forward_identity: Some(endpoint.forward_identity.unwrap_or(true)),
                // Left as it is: an owner may have pointed this imported tool at
                // a connection, and re-importing must not undo that.
                connection: None,
                response_fields: endpoint.response_fields.clone(),
            };

            match upsert_mcp_tool(store, tenant_id, &req).await {
                Ok(_) => count += 1,
                Err(e) => {
                    // Non-fatal: log and continue with the remaining endpoints
                    app_log!(
                        warn,
                        tenant_id = %tenant_id,
                        tool_name = %req.tool_name,
                        error = %e,
                        "Failed to sync endpoint as MCP tool (skipping)"
                    );
                }
            }
        }
    }

    // A tenant's endpoints are the only source of its tools: switch off any tool
    // with no endpoint behind it, or a removed or renamed endpoint stays callable
    // from Claude forever. Only ever this tenant's rows.
    let client = store.get_admin_conn().await?;
    let retired = client
        .execute(
            "UPDATE mcp_tools SET is_active = false, updated_at = NOW()
              WHERE tenant_id = $1 AND is_active AND NOT (tool_name = ANY($2))",
            &[&tenant_id, &expected],
        )
        .await
        .to_store_error()?;

    app_log!(
        info,
        tenant_id = %tenant_id,
        synced = count,
        retired = retired,
        "Synced imported endpoints to mcp_tools"
    );
    Ok(count)
}

/// Re-sync a workspace's tools from *all* its API groups, after any change to
/// them — a single endpoint edited, a group added or deleted. The sync switches
/// off tools missing from the set it is given, so it must always see the whole
/// workspace, never one group. Non-fatal: the
/// change itself is already committed.
/// Returns how many tools were synced, 0 when the resync failed.
pub async fn resync_tenant_tools(store: &EndpointStore, tenant_id: &str) -> usize {
    let groups = match crate::endpoint_store::get_api_groups_by_email::get_api_groups_by_tenant(store, tenant_id).await {
        Ok(g) => g,
        Err(e) => {
            app_log!(warn, tenant_id = %tenant_id, error = %e, "Could not read groups to resync tools");
            return 0;
        }
    };
    match sync_endpoints_as_mcp_tools(store, tenant_id, &groups).await {
        Ok(n) => n,
        Err(e) => {
            app_log!(warn, tenant_id = %tenant_id, error = %e, "Tool resync failed");
            0
        }
    }
}

/// Schema keyword carrying a parameter's name on the wire, when the argument the
/// model sees had to be renamed. The gateway maps it back and strips it from
/// `tools/list`.
pub const WIRE_NAME_KEY: &str = "x-api0-name";

/// Longest property name MCP clients accept.
const MAX_ARG_NAME: usize = 64;

fn is_arg_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.'
}

fn is_valid_arg_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_ARG_NAME && name.chars().all(is_arg_name_char)
}

/// The argument name a client will accept for a parameter's real name.
///
/// MCP clients take property names matching `[A-Za-z0-9_.-]{1,64}`, but plenty of
/// APIs name their parameters otherwise: OData's `$filter`/`$top`, JSON:API's
/// `filter[status]`. Each run of other characters becomes one `_`, then the
/// edges are trimmed: `$filter` → `filter`, `page[size]` → `page_size`.
fn safe_arg_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if is_arg_name_char(c) {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let mut out = out.trim_matches('_').to_string();
    out.truncate(MAX_ARG_NAME);
    if out.is_empty() {
        "param".to_string()
    } else {
        out
    }
}

/// Argument names for `params`, in order. Names that are already valid keep
/// their spelling; the rest are made safe, with a numeric suffix when that
/// collides — `filter` and `$filter` on one endpoint become `filter`, `filter_2`.
fn arg_names(params: &[crate::endpoint_store::models::Parameter]) -> Vec<String> {
    let mut taken: std::collections::HashSet<String> = params
        .iter()
        .filter(|p| is_valid_arg_name(&p.name))
        .map(|p| p.name.clone())
        .collect();

    params
        .iter()
        .map(|p| {
            if is_valid_arg_name(&p.name) {
                return p.name.clone();
            }
            let base = safe_arg_name(&p.name);
            let mut candidate = base.clone();
            let mut n = 2;
            while taken.contains(&candidate) {
                let suffix = format!("_{}", n);
                let mut stem = base.clone();
                stem.truncate(MAX_ARG_NAME - suffix.len());
                candidate = format!("{}{}", stem, suffix);
                n += 1;
            }
            taken.insert(candidate.clone());
            candidate
        })
        .collect()
}

/// Build a minimal JSON Schema from a list of endpoint parameters.
///
/// A parameter whose name a client would reject is exposed under a safe
/// argument name, its real one kept under [`WIRE_NAME_KEY`].
fn build_input_schema(params: &[crate::endpoint_store::models::Parameter]) -> String {
    if params.is_empty() {
        return r#"{"type":"object","properties":{}}"#.to_string();
    }

    let mut properties = serde_json::Map::new();
    let mut required: Vec<serde_json::Value> = Vec::new();

    for (p, arg_name) in params.iter().zip(arg_names(params)) {
        let mut prop = serde_json::Map::new();
        prop.insert("type".into(), serde_json::Value::String("string".into()));
        if !p.description.is_empty() {
            prop.insert(
                "description".into(),
                serde_json::Value::String(p.description.clone()),
            );
        }
        // `alternatives` are other *names* for the parameter (synonyms such as
        // project_name for project), not allowed values: as an `enum` they
        // would tell the client the value must be one of those names. The
        // gateway maps no synonym to the real name either, so they stay out
        // of the schema rather than invite an argument it would not forward.
        if arg_name != p.name {
            prop.insert(WIRE_NAME_KEY.into(), serde_json::Value::String(p.name.clone()));
        }
        if p.required == "true" {
            required.push(serde_json::Value::String(arg_name.clone()));
        }
        properties.insert(arg_name, serde_json::Value::Object(prop));
    }

    let schema = if required.is_empty() {
        serde_json::json!({
            "type": "object",
            "properties": properties
        })
    } else {
        serde_json::json!({
            "type": "object",
            "properties": properties,
            "required": required
        })
    };

    serde_json::to_string(&schema).unwrap_or_else(|_| r#"{"type":"object","properties":{}}"#.to_string())
}

// ── helpers ───────────────────────────────────────────────────────────────────

/// Response fields as stored: trimmed, without blanks or repeats, and None
/// rather than an empty list, which would keep nothing at all.
pub(crate) fn clean_response_fields(fields: Option<&[String]>) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for f in fields.unwrap_or_default().iter().map(|f| f.trim()).filter(|f| !f.is_empty()) {
        if !out.iter().any(|o| o == f) {
            out.push(f.to_string());
        }
    }
    (!out.is_empty()).then_some(out)
}

fn row_to_tool(row: tokio_postgres::Row) -> McpTool {
    // cost_credits is INTEGER NOT NULL in the DB (explicit tools always have a value).
    // Wrap in Some so the gateway can distinguish "has api0 billing" (Some) from
    // "external provider" (None, only possible for virtual/endpoint-based tools).
    let cost_credits_raw: i64 = row.get(6);
    McpTool {
        id:               row.get(0),
        tenant_id:        row.get(1),
        tool_name:        row.get(2),
        backend_url:      row.get(3),
        description:      row.get(4),
        input_schema:     row.get(5),
        cost_credits:     Some(cost_credits_raw),
        timeout_ms:       row.get(7),
        http_verb:        row.get(8),
        content_type:     row.get(9),
        body_template:    row.get(10),
        // Sealed value wins; the plaintext column is the pre-migration fallback.
        static_headers:   row
            .try_get::<_, Option<Vec<u8>>>(16)
            .ok()
            .flatten()
            .and_then(|bytes| {
                let tenant: String = row.get(1);
                secret_box::open(&bytes, &SecretContext { tenant_id: &tenant, purpose: "static_headers" }).ok()
            })
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .or_else(|| row.get::<_, Option<serde_json::Value>>(11)),
        forward_identity: row.get(12),
        connection:       row.try_get::<_, Option<String>>(17).ok().flatten(),
        response_fields:  row.try_get::<_, Option<Vec<String>>>(18).ok().flatten(),
        is_active:        row.get(13),
        created_at:       row.get::<_, chrono::DateTime<Utc>>(14).to_rfc3339(),
        updated_at:       row.get::<_, chrono::DateTime<Utc>>(15).to_rfc3339(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint_store::models::Parameter;

    #[test]
    fn response_fields_are_cleaned_and_an_empty_list_keeps_everything() {
        let given = vec![" name ".to_string(), "".into(), "name".into(), "id".into()];
        assert_eq!(clean_response_fields(Some(&given)), Some(vec!["name".to_string(), "id".to_string()]));
        assert_eq!(clean_response_fields(Some(&[" ".to_string()])), None);
        assert_eq!(clean_response_fields(None), None);
    }

    fn param(name: &str, required: bool) -> Parameter {
        Parameter {
            name: name.into(),
            description: String::new(),
            required: required.to_string(),
            alternatives: vec![],
            ..Default::default()
        }
    }

    fn schema(params: &[Parameter]) -> serde_json::Value {
        serde_json::from_str(&build_input_schema(params)).unwrap()
    }

    #[test]
    fn a_valid_name_is_exposed_unchanged_with_no_wire_name() {
        let s = schema(&[param("user_id", true)]);
        assert!(s["properties"]["user_id"].get(WIRE_NAME_KEY).is_none());
        assert_eq!(s["required"], serde_json::json!(["user_id"]));
    }

    #[test]
    fn an_odata_option_is_renamed_and_keeps_its_wire_name() {
        let s = schema(&[param("$filter", true), param("$top", false)]);
        assert_eq!(s["properties"]["filter"][WIRE_NAME_KEY], "$filter");
        assert_eq!(s["properties"]["top"][WIRE_NAME_KEY], "$top");
        assert!(s["properties"].get("$filter").is_none());
        assert_eq!(s["required"], serde_json::json!(["filter"]));
    }

    #[test]
    fn alternatives_are_synonyms_and_never_restrict_the_value() {
        let mut project = param("project", true);
        project.description = "Azure DevOps project name.".into();
        project.alternatives = vec!["project_name".into(), "team_project".into()];
        let s = schema(&[project]);
        let prop = &s["properties"]["project"];
        assert!(prop.get("enum").is_none());
        assert_eq!(prop["type"], "string");
        assert_eq!(prop["description"], "Azure DevOps project name.");
        // Nor do the synonyms become arguments of their own.
        assert_eq!(s["properties"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn bracketed_names_collapse_to_underscores() {
        assert_eq!(safe_arg_name("filter[status]"), "filter_status");
        assert_eq!(safe_arg_name("page[size]"), "page_size");
        assert_eq!(safe_arg_name("$$$"), "param");
    }

    #[test]
    fn a_rename_never_takes_an_existing_parameters_name() {
        let names = arg_names(&[param("$filter", false), param("filter", false)]);
        assert_eq!(names, vec!["filter_2".to_string(), "filter".to_string()]);
    }

    #[test]
    fn long_names_are_cut_to_what_clients_accept() {
        let long = format!("${}", "a".repeat(80));
        let names = arg_names(&[param(&long, false)]);
        assert_eq!(names[0].len(), MAX_ARG_NAME);
        assert!(is_valid_arg_name(&names[0]));
    }
}
