use crate::app_log;
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::models::{ApiKeyInfo, KeyPreference};
use crate::endpoint_store::{EndpointStore, StoreError};
use crate::infra::db::PgConnection;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::Utc;
use rand::{rng, RngCore};
use sha2::{Digest, Sha256};
use uuid::Uuid;

/// Algorithm version embedded in every generated key.
///
/// Increment to v2, v3 … whenever the key format or generation algorithm
/// changes. Validators can inspect `parts[1]` and dispatch to the matching
/// verification path, keeping old keys valid during a migration window.
const KEY_VERSION: &str = "v1";

/// Generate a secure API key.
///
/// Format:  `sk_v1_<43 base64url chars>`  (50 chars total)
/// Entropy: 32 bytes = 256 bits from the OS CSPRNG.
///
/// The version segment lets us change the algorithm later without ambiguity —
/// a future `sk_v2_…` key will be recognisably distinct from a `sk_v1_…` key,
/// so validators can reject unsupported versions or apply per-version logic.
pub fn generate_secure_key() -> String {
    let mut bytes = [0u8; 32]; // 256 bits
    rng().fill_bytes(&mut bytes);
    format!("sk_{KEY_VERSION}_{}", URL_SAFE_NO_PAD.encode(bytes))
}

/// Hash the API key for secure storage.
pub fn hash_api_key(key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(key.as_bytes());
    let result = hasher.finalize();
    URL_SAFE_NO_PAD.encode(result)
}

/// Extract a short, non-sensitive display prefix from any `sk_<ver>_<payload>` key.
///
/// Returns the first 6 chars of the payload as `sk_XXXXXX`.  This is safe to
/// store and show in the UI; it lets users identify a key without exposing
/// enough entropy to assist brute-force attacks.
///
/// Behaviour on malformed input:
/// - Uses `splitn(3, '_')` so it never over-splits a payload that contains `_`.
/// - Bounds the slice with `.min(6)` — no panic, no matter how short the key.
/// - Returns the stub `"sk_???"` for inputs that have no recognisable payload.
pub fn extract_key_prefix(key: &str) -> String {
    // Expected segments: ["sk", "<version>", "<payload>"]
    let mut iter = key.splitn(3, '_');
    let _scheme  = iter.next().unwrap_or("");   // "sk"
    let _version = iter.next().unwrap_or("");   // "v1" / "live" (legacy) / …
    let payload  = iter.next().unwrap_or("");   // random payload

    if payload.is_empty() {
        // Malformed key: return a fixed stub rather than panicking.
        return "sk_???".to_string();
    }

    let end = payload.len().min(6);
    format!("sk_{}", &payload[..end])
}

/// The keys that reach a workspace's tools, `$1` being its id. A key made when
/// someone connects a client to another workspace's connector lives in that
/// person's own workspace (`tenant_id`, which pays for it) but reaches the
/// other one (`provider_tenant_id`): it is that other workspace's to list and
/// cut off, not its home's.
pub(crate) const REACHES_TENANT: &str =
    "(provider_tenant_id = $1 OR (provider_tenant_id IS NULL AND tenant_id = $1))";

/// Get API keys status for a tenant: the keys that reach it (REACHES_TENANT).
pub async fn get_api_keys_status(
    store: &EndpointStore,
    tenant_id: &str,
) -> Result<KeyPreference, StoreError> {
    app_log!(debug, tenant_id = %tenant_id, "Checking API keys status");

    let client = store.get_conn(Some(tenant_id)).await?;

    // 1. Get balance and name from the tenant
    let tenant_row = client
        .query_opt(
            "SELECT credit_balance, name FROM tenants WHERE id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    let (balance, _tenant_name) = match tenant_row {
        Some(row) => (row.get::<_, i64>(0), row.get::<_, String>(1)),
        None => return Err(StoreError::NotFound(format!("Tenant {} not found", tenant_id))),
    };

    app_log!(debug, tenant_id = %tenant_id, balance = balance, "Retrieved credit balance from tenant");

    // 2. Count the active keys that reach this tenant. A key reaching it from
    // another home workspace is hidden from it by row-level security, so this
    // reads past it, on the admin connection, with the tenant in the query.
    let admin = store.get_admin_conn().await?;
    let key_count_row = admin
        .query_one(
            &format!("SELECT COUNT(*) FROM api_keys WHERE {REACHES_TENANT} AND is_active = true"),
            &[&tenant_id],
        )
        .await
        .to_store_error()?;
    let key_count: i64 = key_count_row.get(0);

    app_log!(debug, tenant_id = %tenant_id, active_key_count = key_count, "Found active API keys");

    if key_count == 0 {
        return Ok(KeyPreference {
            has_keys: false,
            active_key_count: 0,
            keys: vec![],
            balance,
            tenant_id: tenant_id.to_string(),
            tenant_name: _tenant_name,
            ..Default::default()
        });
    }

    // 3. Get key details
    let rows = admin
        .query(
            &format!(
                "SELECT id, key_prefix, key_name, generated_at, last_used, usage_count
                   FROM api_keys
                  WHERE {REACHES_TENANT} AND is_active = true
                  ORDER BY generated_at DESC"
            ),
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    let mut keys = Vec::new();
    for row in rows {
        keys.push(ApiKeyInfo {
            id: row.get(0),
            key_prefix: row.get(1),
            key_name: row.get(2),
            generated_at: row.get::<_, chrono::DateTime<chrono::Utc>>(3).to_rfc3339(),
            last_used: row
                .get::<_, Option<chrono::DateTime<chrono::Utc>>>(4)
                .map(|dt| dt.to_rfc3339()),
            usage_count: row.get::<_, i64>(5),
            ..Default::default()
        });
    }

    Ok(KeyPreference {
        has_keys: true,
        active_key_count: key_count as usize,
        keys,
        balance,
        tenant_id: tenant_id.to_string(),
        tenant_name: _tenant_name,
        ..Default::default()
    })
}

/// Revoke a specific API key: one that reaches the tenant (REACHES_TENANT),
/// which is what the tenant's key list shows.
pub async fn revoke_api_key(
    store: &EndpointStore,
    tenant_id: &str,
    key_id: &str,
) -> Result<bool, StoreError> {
    // Admin connection, tenant in the query: see get_api_keys_status.
    let client = store.get_admin_conn().await?;

    let revoked = client
        .execute(
            &format!("UPDATE api_keys SET is_active = false WHERE {REACHES_TENANT} AND id = $2 AND is_active = true"),
            &[&tenant_id, &key_id],
        )
        .await
        .to_store_error()?;

    Ok(revoked > 0)
}

/// Revoke all API keys for a tenant
pub async fn revoke_all_api_keys(
    store: &EndpointStore,
    tenant_id: &str,
) -> Result<u64, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;

    let count = client
        .execute(
            "UPDATE api_keys SET is_active = false WHERE tenant_id = $1 AND is_active = true",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    Ok(count)
}

/// Record API key usage
#[allow(dead_code)]
pub async fn record_api_key_usage(store: &EndpointStore, key_id: &str) -> Result<(), StoreError> {
    let client = store.get_admin_conn().await?;
    let now = Utc::now();

    client
        .execute(
            "UPDATE api_keys SET
             last_used = $1,
             usage_count = usage_count + 1
             WHERE id = $2 AND is_active = true",
            &[&now, &key_id],
        )
        .await
        .to_store_error()?;

    Ok(())
}

/// Validate an API key and return the key_id and email if valid.
/// If expected_tenant_id is provided, the key MUST belong to that tenant.
/// Returns (email, key_id, tenant_id, provider_tenant_id) for a valid key.
pub async fn validate_api_key(
    store: &EndpointStore,
    key: &str,
    expected_tenant_id: Option<&str>,
) -> Result<Option<(String, String, String, Option<String>)>, StoreError> {
    let client = store.get_admin_conn().await?;
    let key_hash = hash_api_key(key);

    let row = if let Some(expected_id) = expected_tenant_id {
        client
            .query_opt(
                "SELECT id, email, tenant_id, provider_tenant_id
                 FROM api_keys
                 WHERE key_hash = $1
                   AND tenant_id = $2
                   AND is_active = true
                   AND (expires_at IS NULL OR expires_at > NOW())",
                &[&key_hash, &expected_id],
            )
            .await
            .to_store_error()?
    } else {
        client
            .query_opt(
                "SELECT id, email, tenant_id, provider_tenant_id
                 FROM api_keys
                 WHERE key_hash = $1
                   AND is_active = true
                   AND (expires_at IS NULL OR expires_at > NOW())",
                &[&key_hash],
            )
            .await
            .to_store_error()?
    };

    Ok(row.map(|r| (
        r.get::<_, String>(1),                        // email
        r.get::<_, String>(0),                        // key_id
        r.get::<_, Option<String>>(2).unwrap_or_default(), // tenant_id
        r.get::<_, Option<String>>(3),                // provider_tenant_id
    )))
}

/// Whether a key of `tenant_id` may act for `email` — name them in X-User-Email,
/// so that their plan pays and the tenant's backend sees and signs in as them.
///
/// Only a tenant the person agreed to: their own default tenant, or a provider
/// they hold an active consumer key for, which the OAuth consent flow or they
/// themselves issued. Membership is not enough: an owner can add anyone api0
/// already knows without asking them (tenant_members::add_or_invite).
/// The roles whose keys may name someone else in X-User-Email.
const ACT_FOR_ROLES: &[&str] = &["owner", "admin"];

pub async fn tenant_may_act_for(
    store: &EndpointStore,
    tenant_id: &str,
    key_owner: &str,
    email: &str,
) -> Result<bool, StoreError> {
    let client = store.get_admin_conn().await?;
    // Two conditions. The key is an owner's or admin's: any member can make a
    // key for their workspace, and with it would otherwise sign in downstream
    // as any colleague, with that colleague's stored credential. And the person
    // named agreed to this tenant.
    let row = client
        .query_one(
            "SELECT EXISTS (
                 SELECT 1 FROM tenant_users
                  WHERE tenant_id = $2 AND LOWER(email) = $3
                    AND role = ANY($4)
             ) AND (
                 EXISTS (
                     SELECT 1 FROM user_preferences
                      WHERE LOWER(email) = $1 AND default_tenant_id = $2
                 ) OR EXISTS (
                     SELECT 1 FROM api_keys
                      WHERE LOWER(email) = $1
                        AND provider_tenant_id = $2
                        AND is_active = true
                        AND (expires_at IS NULL OR expires_at > NOW())
                 )
             )",
            &[
                &email.trim().to_lowercase(),
                &tenant_id,
                &key_owner.trim().to_lowercase(),
                &ACT_FOR_ROLES,
            ],
        )
        .await
        .to_store_error()?;
    Ok(row.get(0))
}

/// Get usage statistics for a specific API key
pub async fn get_api_key_usage(
    store: &EndpointStore,
    key_id: &str,
    tenant_id: &str,
) -> Result<Option<ApiKeyInfo>, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;

    let row = client
        .query_opt(
            "SELECT id, key_prefix, key_name, generated_at, last_used, usage_count
             FROM api_keys
             WHERE id = $1 AND tenant_id = $2 AND is_active = true",
            &[&key_id, &tenant_id],
        )
        .await
        .to_store_error()?;

    Ok(row.map(|r| ApiKeyInfo {
        id: r.get(0),
        key_prefix: r.get(1),
        key_name: r.get(2),
        generated_at: r.get::<_, chrono::DateTime<chrono::Utc>>(3).to_rfc3339(),
        last_used: r
            .get::<_, Option<chrono::DateTime<chrono::Utc>>>(4)
            .map(|dt| dt.to_rfc3339()),
        usage_count: r.get::<_, i64>(5),
        ..Default::default()
    }))
}

#[allow(dead_code)]
pub async fn update_credit_balance(
    store: &EndpointStore,
    tenant_id: &str,
    email: &str,
    amount: i64,
    action_type: &str,
    description: Option<&str>,
) -> Result<i64, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;
    update_credit_balance_with_conn(&client, tenant_id, email, amount, action_type, description).await
}

pub async fn update_credit_balance_with_conn(
    client: &PgConnection,
    tenant_id: &str,
    email: &str,
    amount: i64,
    action_type: &str,
    description: Option<&str>,
) -> Result<i64, StoreError> {
    client
        .execute(
            "UPDATE tenants SET credit_balance = credit_balance + $1 WHERE id = $2",
            &[&amount, &tenant_id],
        )
        .await
        .to_store_error()?;

    let balance_row = client
        .query_one(
            "SELECT credit_balance FROM tenants WHERE id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;

    let new_balance: i64 = balance_row.get(0);

    let desc: Option<String> = description.map(|s| s.to_string());
    if let Err(e) = client
        .execute(
            "INSERT INTO credit_transactions \
             (tenant_id, email, amount, balance_after, action_type, description) \
             VALUES ($1, $2, $3, $4, $5, $6)",
            &[&tenant_id, &email, &amount, &new_balance, &action_type, &desc],
        )
        .await
    {
        app_log!(error,
            tenant_id = %tenant_id,
            email = %email,
            action_type = %action_type,
            amount = amount,
            "Failed to record credit transaction: {}", e
        );
    }

    Ok(new_balance)
}

pub async fn get_credit_transactions(
    store: &EndpointStore,
    tenant_id: &str,
    limit: i64,
) -> Result<Vec<crate::endpoint_store::models::CreditTransaction>, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;

    let rows = client
        .query(
            "SELECT id, tenant_id, email, amount, balance_after, action_type, description, created_at \
             FROM credit_transactions \
             WHERE tenant_id = $1 \
             ORDER BY created_at DESC \
             LIMIT $2",
            &[&tenant_id, &limit],
        )
        .await
        .to_store_error()?;

    Ok(rows.iter().map(|row| {
        crate::endpoint_store::models::CreditTransaction {
            id: row.get::<_, i64>(0),
            tenant_id: row.get::<_, String>(1),
            email: row.get::<_, String>(2),
            amount: row.get::<_, i64>(3),
            balance_after: row.get::<_, i64>(4),
            action_type: row.get::<_, String>(5),
            description: row.get::<_, Option<String>>(6),
            created_at: row.get::<_, chrono::DateTime<chrono::Utc>>(7).to_rfc3339(),
            ..Default::default()
        }
    }).collect())
}

/// Get credit balance for a specific tenant
pub async fn get_credit_balance(store: &EndpointStore, tenant_id: &str) -> Result<i64, StoreError> {
    let client = store.get_conn(Some(tenant_id)).await?;
    
    let row = client
        .query_one(
            "SELECT credit_balance FROM tenants WHERE id = $1",
            &[&tenant_id],
        )
        .await
        .to_store_error()?;
        
    Ok(row.get(0))
}

/// Generate a new API key for a user
pub async fn generate_api_key(
    store: &EndpointStore,
    email: &str,
    key_name: &str,
    tenant_id: Option<&str>,
) -> Result<(String, String, String), StoreError> {
    generate_api_key_with_provider(store, email, key_name, tenant_id, None).await
}

/// Generate a new API key, optionally scoped to a provider tenant.
pub async fn generate_api_key_with_provider(
    store: &EndpointStore,
    email: &str,
    key_name: &str,
    explicit_tenant_id: Option<&str>,
    provider_tenant_id: Option<&str>,
) -> Result<(String, String, String), StoreError> {
    use crate::endpoint_store::tenant_management;

    // 1. Resolve billing tenant_id
    let tenant_id = if let Some(tid) = explicit_tenant_id {
        tid.to_string()
    } else {
        let tenant = tenant_management::get_default_tenant(store, email).await?;
        tenant.id
    };

    let mut client = store.get_conn(Some(&tenant_id)).await?;
    let tx = client.transaction().await.to_store_error()?;

    let new_key = generate_secure_key();
    let key_hash = hash_api_key(&new_key);
    let key_prefix = extract_key_prefix(&new_key);
    let now = Utc::now();
    let key_id = Uuid::new_v4().to_string();

    // Consumer keys (provider_tenant_id set) expire after 1 year by default;
    // admin/tenant keys never expire (NULL) unless an explicit expires_at is desired.
    let expires_at: Option<chrono::DateTime<chrono::Utc>> = if provider_tenant_id.is_some() {
        Some(now + chrono::Duration::days(365))
    } else {
        None
    };

    tx.execute(
        "INSERT INTO api_keys (
            id, email, key_hash, key_prefix, key_name,
            generated_at, usage_count, is_active, tenant_id, provider_tenant_id, expires_at
        ) VALUES ($1, $2, $3, $4, $5, $6, 0, true, $7, $8, $9)",
        &[
            &key_id as &(dyn tokio_postgres::types::ToSql + Sync),
            &email as &(dyn tokio_postgres::types::ToSql + Sync),
            &key_hash as &(dyn tokio_postgres::types::ToSql + Sync),
            &key_prefix as &(dyn tokio_postgres::types::ToSql + Sync),
            &key_name as &(dyn tokio_postgres::types::ToSql + Sync),
            &now as &(dyn tokio_postgres::types::ToSql + Sync),
            &tenant_id as &(dyn tokio_postgres::types::ToSql + Sync),
            &provider_tenant_id as &(dyn tokio_postgres::types::ToSql + Sync),
            &expires_at as &(dyn tokio_postgres::types::ToSql + Sync),
        ],
    )
    .await
    .to_store_error()?;

    tx.commit().await.to_store_error()?;

    // Record the consumer relationship so a provider can see who reaches its
    // tools. After the commit, and on its own connection: the key is the thing
    // that had to be atomic, and a missing link costs visibility, not access.
    if let Some(ptid) = provider_tenant_id {
        if let Err(e) = tenant_management::link_consumer_to_tenant(store, email, ptid).await {
            app_log!(
                warn,
                email = %email,
                provider_tenant_id = %ptid,
                error = %e,
                "Could not link consumer to provider tenant (non-fatal)"
            );
        }
    }

    Ok((new_key, key_prefix, key_id))
}
