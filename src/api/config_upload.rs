use crate::app_log;
use crate::endpoint_store::mcp_tools_management::resync_tenant_tools;
use crate::endpoint_store::tenant_management::get_or_create_personal_tenant;
use crate::endpoint_store::{generate_id_from_text, ApiGroupWithEndpoints, ApiStorage};
use crate::infra::models::UploadRequest;
use crate::{endpoint_store::EndpointStore, infra::formatter::YamlFormatter, infra::models::UploadResponse};
use actix_web::{web, HttpResponse, Responder};
use base64::{engine::general_purpose, Engine};
use std::sync::Arc;
/// Detect if content is base64 encoded or plain text
fn is_base64_content(content: &str) -> bool {
    // Check if content looks like base64
    if content.is_empty() {
        return false;
    }

    // Base64 content should not contain typical YAML/JSON keywords at the start
    let trimmed = content.trim();
    if trimmed.starts_with("api_groups:")
        || trimmed.starts_with("{")
        || trimmed.starts_with("endpoints:")
    {
        return false;
    }

    // Check if all characters are valid base64 characters
    let cleaned: String = content.chars().filter(|c| !c.is_whitespace()).collect();

    // Base64 should have reasonable length and valid characters
    if cleaned.len() < 10 {
        return false;
    }

    cleaned
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
}

/// Clean and normalize base64 content
fn clean_base64_content(content: &str) -> String {
    content
        .chars()
        .filter(|c| !c.is_whitespace())
        .filter(|&c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
        .collect()
}

/// Decode content - handles both base64 and plain text
fn decode_content(content: &str) -> Result<Vec<u8>, String> {
    if is_base64_content(content) {
        // Content appears to be base64 - try to decode it
        let cleaned_content = clean_base64_content(content);

        // Try multiple decoding strategies
        if let Ok(bytes) = general_purpose::STANDARD.decode(&cleaned_content) {
            return Ok(bytes);
        }

        if let Ok(bytes) = general_purpose::URL_SAFE.decode(&cleaned_content) {
            return Ok(bytes);
        }

        if let Ok(bytes) = general_purpose::URL_SAFE_NO_PAD.decode(&cleaned_content) {
            return Ok(bytes);
        }

        // Try adding padding
        let mut padded_content = cleaned_content.clone();
        while !padded_content.len().is_multiple_of(4) {
            padded_content.push('=');
        }

        if let Ok(bytes) = general_purpose::STANDARD.decode(&padded_content) {
            return Ok(bytes);
        }

        Err("Failed to decode base64 content with all strategies".to_string())
    } else {
        // Content appears to be plain text - return as UTF-8 bytes
        Ok(content.as_bytes().to_vec())
    }
}

// Handler for uploading API configuration
/// Does this file already carry an api0 config, i.e. a top-level `api_groups`?
///
/// Checked structurally rather than by matching an `api_groups:` prefix: a leading
/// comment block or `---` defeats a prefix test, and hand-written api0 specs
/// usually open with comments. serde_yaml parses JSON too, so this covers both
/// upload formats.
fn is_already_api0_format(content: &str) -> bool {
    serde_yaml::from_str::<serde_yaml::Value>(content)
        .ok()
        .and_then(|value| value.get("api_groups").cloned())
        .is_some()
}

/// Identity of an endpoint for duplicate detection: its verb and full URL.
///
/// The verb is part of it because `GET /users` and `POST /users` are distinct
/// operations on the same URL. Trailing slashes and case are ignored, so
/// `https://API.x.com/` + `users/` matches `https://api.x.com` + `/users`.
fn endpoint_url_key(verb: &str, base: &str, path: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    let path = path.trim().trim_matches('/');
    format!("{} {}/{}", verb.trim(), base, path)
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

pub async fn upload_api_config(
    store: web::Data<Arc<EndpointStore>>,
    formatter: web::Data<Arc<YamlFormatter>>,
    upload_data: web::Json<UploadRequest>,
) -> impl Responder {
    let is_base64 = is_base64_content(&upload_data.file_content);

    app_log!(info,
        email = %upload_data.email,
        filename = %upload_data.file_name,
        original_content_length = upload_data.file_content.len(),
        detected_format = if is_base64 { "base64" } else { "plain_text" },
        "Received HTTP upload request via Actix"
    );

    // Decode content (base64 or plain text)
    let file_bytes = match decode_content(&upload_data.file_content) {
        Ok(bytes) => {
            app_log!(
                info,
                decoded_size = bytes.len(),
                format_detected = if is_base64 { "base64" } else { "plain_text" },
                "Successfully processed file content"
            );
            bytes
        }
        Err(e) => {
            app_log!(error,
                error = %e,
                content_sample = %upload_data.file_content.chars().take(100).collect::<String>(),
                "Failed to process file content"
            );
            return HttpResponse::BadRequest().json(UploadResponse {
                success: false,
                message: format!("Invalid file content: {}", e),
                imported_count: 0,
                group_count: 0,
                duplicates_skipped: 0,
                ..Default::default()
            });
        }
    };

    // Convert to UTF-8 string
    let file_content = match String::from_utf8(file_bytes.clone()) {
        Ok(content) => content,
        Err(e) => {
            app_log!(warn,
                error = %e,
                "File content is not valid UTF-8, attempting lossy conversion"
            );

            let lossy_content = String::from_utf8_lossy(&file_bytes);
            if lossy_content.trim().is_empty() {
                return HttpResponse::BadRequest().json(UploadResponse {
                    success: false,
                    message: "File content is empty or not valid text".to_string(),
                    imported_count: 0,
                    group_count: 0,
                    duplicates_skipped: 0,
                    ..Default::default()
                });
            }

            app_log!(info, "Using lossy UTF-8 conversion");
            lossy_content.to_string()
        }
    };

    // Pick the format. The extension decides, except that a ".json" file whose
    // content is not JSON is read as YAML: people save YAML specs under a .json
    // name, and JSON itself is valid YAML, so nothing is lost by falling back.
    let lower_name = upload_data.file_name.to_lowercase();
    let mut is_yaml = lower_name.ends_with(".yaml") || lower_name.ends_with(".yml");
    let is_json_ext = lower_name.ends_with(".json");
    if is_json_ext && serde_json::from_str::<serde_json::Value>(&file_content).is_err() {
        app_log!(info, "File named .json does not hold JSON, reading it as YAML");
        is_yaml = true;
    }
    let is_json = is_json_ext && !is_yaml;

    // Format the content if it's YAML and formatter is available.
    // Skip AI formatting when the content is already in api0 format, because the
    // AI model has a limited output-token budget and will truncate large specs,
    // leaving only a partial set of endpoints in the database.
    let already_in_api0_format = is_already_api0_format(&file_content);

    let processed_content =
        if !already_in_api0_format
            && is_yaml
        {
            match formatter
                .format_yaml(
                    file_content.as_bytes(),
                    &upload_data.file_name,
                    &crate::admin::model_config::uploader_llm(&store).await,
                )
                .await
            {
                Ok((formatted, spend)) => {
                    if let Some(spend) = &spend {
                        crate::payment::llm_wallet::record_platform_call(
                            &store,
                            upload_data.tenant_id.as_deref(),
                            &upload_data.email,
                            "yaml-import",
                            spend,
                        )
                        .await;
                    }
                    match String::from_utf8(formatted) {
                        Ok(content) => {
                            app_log!(info, "Successfully formatted YAML content");
                            content
                        }
                        Err(_) => {
                            app_log!(warn, "Formatted content is not valid UTF-8, using original");
                            file_content
                        }
                    }
                }
                Err(e) => {
                    app_log!(warn,
                        error = %e,
                        "Failed to format YAML, proceeding with original content"
                    );
                    file_content
                }
            }
        } else if is_yaml {
            // Already in api0 format — use as-is, no AI reformatting needed
            app_log!(info, "YAML already in api0 format (api_groups:), skipping AI formatter");
            file_content
        } else if is_json {
            // Pretty print JSON if possible
            match serde_json::from_str::<serde_json::Value>(&file_content) {
                Ok(json_value) => serde_json::to_string_pretty(&json_value).unwrap_or(file_content),
                Err(_) => file_content,
            }
        } else {
            file_content
        };

    // Parse the content based on file extension
    let api_storage =
        if is_yaml {
            match serde_yaml::from_str::<ApiStorage>(&processed_content) {
                Ok(storage) => storage,
                Err(e) => {
                    app_log!(error,
                        error = %e,
                        content_preview = %processed_content.chars().take(200).collect::<String>(),
                        "Failed to parse YAML content"
                    );
                    return HttpResponse::BadRequest().json(UploadResponse {
                        success: false,
                        message: format!("Invalid YAML format: {}", e),
                        imported_count: 0,
                        group_count: 0,
                        duplicates_skipped: 0,
                        ..Default::default()
                    });
                }
            }
        } else if is_json {
            match serde_json::from_str::<ApiStorage>(&processed_content) {
                Ok(storage) => storage,
                Err(e) => {
                    app_log!(error,
                        error = %e,
                        content_preview = %processed_content.chars().take(200).collect::<String>(),
                        "Failed to parse JSON content"
                    );
                    return HttpResponse::BadRequest().json(UploadResponse {
                        success: false,
                        message: format!("Invalid JSON format: {}", e),
                        imported_count: 0,
                        group_count: 0,
                        duplicates_skipped: 0,
                        ..Default::default()
                    });
                }
            }
        } else {
            return HttpResponse::BadRequest().json(UploadResponse {
            success: false,
            message:
                "Unsupported file format. Please upload YAML (.yaml/.yml) or JSON (.json) files."
                    .to_string(),
            imported_count: 0,
            group_count: 0,
            duplicates_skipped: 0,
            ..Default::default()
        });
        };

    // Validate and process API groups
    let group_count = api_storage.api_groups.len();
    if group_count == 0 {
        return HttpResponse::BadRequest().json(UploadResponse {
            success: false,
            message: "No API groups found in the file".to_string(),
            imported_count: 0,
            group_count: 0,
            duplicates_skipped: 0,
            ..Default::default()
        });
    }

    // Process groups and endpoints
    let mut processed_groups = Vec::new();
    // The import replaces the workspace's endpoints, so a duplicate can only come
    // from the payload itself — typically the LLM formatter emitting the same
    // operation twice, or under two groups. The first occurrence wins.
    let mut seen_urls = std::collections::HashSet::new();
    let mut duplicate_count = 0;
    for mut group in api_storage.api_groups {
        // Generate ID for group if missing
        if group.group.id.trim().is_empty() {
            group.group.id = generate_id_from_text(&group.group.name);
        }

        // Provide default base URL if empty
        if group.group.base.trim().is_empty() {
            group.group.base = "https://api.example.com".to_string();
        }

        // Process endpoints
        let mut processed_endpoints = Vec::new();
        for mut endpoint in group.endpoints {
            // Generate ID for endpoint if missing
            if endpoint.id.trim().is_empty() {
                endpoint.id = generate_id_from_text(&endpoint.text);
            }

            // Inherit from group or provide default if empty
            if endpoint.base.trim().is_empty() {
                endpoint.base = group.group.base.clone();
            }

            // Same inheritance for identity forwarding, so a group pointed at a
            // third-party API can say `forward_identity: false` once instead of
            // repeating it on every endpoint.
            if endpoint.forward_identity.is_none() {
                endpoint.forward_identity = group.group.forward_identity;
            }

            let key = endpoint_url_key(&endpoint.verb, &endpoint.base, &endpoint.path);
            if !seen_urls.insert(key) {
                app_log!(info,
                    verb = %endpoint.verb,
                    base = %endpoint.base,
                    path = %endpoint.path,
                    endpoint_id = %endpoint.id,
                    "Skipping duplicate endpoint URL in import"
                );
                duplicate_count += 1;
                continue;
            }

            endpoint.group_id = group.group.id.clone();
            processed_endpoints.push(endpoint);
        }

        processed_groups.push(ApiGroupWithEndpoints {
            group: group.group,
            endpoints: processed_endpoints,
            ..Default::default()
        });
    }

    // Save to database
    match store
        .replace_user_api_groups(
            &upload_data.email,
            processed_groups.clone(),
            upload_data.tenant_id.as_deref(),
        )
        .await
    {
        Ok(endpoint_count) => {
            app_log!(info,
                email = %upload_data.email,
                endpoint_count = endpoint_count,
                group_count = group_count,
                "Successfully imported API groups and endpoints"
            );

            // ── Sync to MCP tools ─────────────────────────────────────────────
            // Resolve the tenant for this user so we have a tenant_id to attach
            // the tools to. Non-fatal: import is already committed above.
            let sync_tenant = match upload_data.tenant_id.clone() {
                // Membership was already verified by replace_user_api_groups above,
                // which refuses a tenant the caller does not belong to.
                Some(explicit) => Ok(explicit),
                None => get_or_create_personal_tenant(&store, &upload_data.email)
                    .await
                    .map(|tenant| tenant.id),
            };

            // The whole workspace is resynced, not just this file: the sync
            // switches off imported tools missing from the set it is given, and
            // an upload now keeps the groups it does not mention.
            let synced = match sync_tenant {
                Ok(tenant_id) => resync_tenant_tools(&store, &tenant_id).await,
                Err(e) => {
                    app_log!(warn,
                        error = %e,
                        email = %upload_data.email,
                        "Could not resolve tenant for MCP sync (non-fatal)"
                    );
                    0
                }
            };

            app_log!(info,
                email = %upload_data.email,
                mcp_tools_synced = synced,
                "MCP tool sync complete"
            );

            HttpResponse::Ok().json(UploadResponse {
                success: true,
                message: if duplicate_count > 0 {
                    format!(
                        "API groups and endpoints successfully imported ({} MCP tools synced, {} duplicate endpoint URLs skipped)",
                        synced, duplicate_count
                    )
                } else {
                    format!(
                        "API groups and endpoints successfully imported ({} MCP tools synced)",
                        synced
                    )
                },
                imported_count: endpoint_count as i32,
                group_count: group_count as i32,
                duplicates_skipped: duplicate_count,
                ..Default::default()
            })
        }
        Err(e) => {
            app_log!(error,
                error = %e,
                email = %upload_data.email,
                "Failed to import API groups"
            );
            // A refused import (wrong tenant, bad input) is the caller's to fix;
            // as a 500 its message was replaced by a generic one on the way out.
            let mut status = if matches!(e, crate::endpoint_store::StoreError::InvalidInput(_)) {
                HttpResponse::BadRequest()
            } else {
                HttpResponse::InternalServerError()
            };
            status.json(UploadResponse {
                success: false,
                message: format!("Failed to import API groups: {}", e),
                imported_count: 0,
                group_count: 0,
                duplicates_skipped: 0,
                ..Default::default()
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::endpoint_url_key;

    #[test]
    fn same_url_with_slash_and_case_differences_collides() {
        assert_eq!(
            endpoint_url_key("GET", "https://API.x.com/", "users/"),
            endpoint_url_key("get", "https://api.x.com", "/users"),
        );
    }

    #[test]
    fn different_verbs_on_same_url_are_distinct() {
        assert_ne!(
            endpoint_url_key("GET", "https://api.x.com", "/users"),
            endpoint_url_key("POST", "https://api.x.com", "/users"),
        );
    }

    #[test]
    fn root_path_matches_bare_base() {
        assert_eq!(
            endpoint_url_key("GET", "https://api.x.com", "/"),
            endpoint_url_key("GET", "https://api.x.com/", ""),
        );
    }
}
