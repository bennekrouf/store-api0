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
/// How long a refresh token lives, which the gateway sets (its
/// `oauth_code::REFRESH_TTL_SECS`). Kept in step by hand: it only widens the
/// act-for window above, and the gateway's own constant decides refreshes.
pub const OAUTH_REFRESH_TTL_SECS: i64 = 30 * 24 * 3600;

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
                        AND (
                            expires_at IS NULL OR expires_at > NOW()
                            -- A connector's key lives an hour and is renewed
                            -- by refresh, so its consent outlasts the key: it
                            -- holds as long as the refresh token could.
                            OR (oauth_family IS NOT NULL
                                AND expires_at > NOW() - make_interval(secs => $5))
                        )
                 )
             )",
            &[
                &email.trim().to_lowercase(),
                &tenant_id,
                &key_owner.trim().to_lowercase(),
                &ACT_FOR_ROLES,
                &(OAUTH_REFRESH_TTL_SECS as f64),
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

/// Generate a new API key, optionally scoped to a provider tenant, with the
/// default lifetime (see [`KeyOptions`]).
pub async fn generate_api_key_with_provider(
    store: &EndpointStore,
    email: &str,
    key_name: &str,
    explicit_tenant_id: Option<&str>,
    provider_tenant_id: Option<&str>,
) -> Result<(String, String, String), StoreError> {
    let minted = generate_api_key_with_options(
        store,
        email,
        key_name,
        explicit_tenant_id,
        provider_tenant_id,
        KeyOptions::default(),
    )
    .await?;
    Ok((minted.key, minted.key_prefix, minted.key_id))
}

/// The longest explicit lifetime a caller may ask for. Longer than the default
/// consumer year, so no caller can ask for a key that outlives it by much.
pub const MAX_EXPIRES_IN_SECS: i64 = 400 * 24 * 3600;
/// The shortest. A key that expires before the client can use it is a mistake.
pub const MIN_EXPIRES_IN_SECS: i64 = 60;

/// How a key is minted beyond who it is for.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyOptions {
    /// An explicit lifetime in seconds. `None` keeps the default: one year for
    /// a consumer key (provider_tenant_id set), no expiry otherwise.
    pub expires_in_secs: Option<i64>,
    /// The key starts an OAuth token chain (`api_keys.oauth_family` = its own
    /// id), which a refresh token can later rotate.
    pub oauth_chain: bool,
}

/// A freshly minted key. The raw `key` is never stored and is returned once.
#[derive(Debug, Clone)]
pub struct MintedKey {
    pub key: String,
    pub key_prefix: String,
    pub key_id: String,
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// The expiry a key gets: the explicit lifetime if one was asked for, checked
/// against the bounds; else the default for its kind.
pub fn resolve_expiry(
    now: chrono::DateTime<chrono::Utc>,
    expires_in_secs: Option<i64>,
    is_consumer: bool,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, StoreError> {
    match expires_in_secs {
        Some(secs) if !(MIN_EXPIRES_IN_SECS..=MAX_EXPIRES_IN_SECS).contains(&secs) => {
            Err(StoreError::InvalidInput(format!(
                "expires_in_secs must be between {} and {}",
                MIN_EXPIRES_IN_SECS, MAX_EXPIRES_IN_SECS
            )))
        }
        Some(secs) => Ok(Some(now + chrono::Duration::seconds(secs))),
        // Consumer keys expire after 1 year by default; admin/tenant keys never.
        None if is_consumer => Ok(Some(now + chrono::Duration::days(365))),
        None => Ok(None),
    }
}

/// Insert a key row. The caller owns the transaction.
#[allow(clippy::too_many_arguments)]
async fn insert_key(
    tx: &deadpool_postgres::Transaction<'_>,
    email: &str,
    key_name: &str,
    tenant_id: &str,
    provider_tenant_id: Option<&str>,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
    oauth_family: Option<&str>,
    key_id: &str,
) -> Result<MintedKey, StoreError> {
    let new_key = generate_secure_key();
    let key_hash = hash_api_key(&new_key);
    let key_prefix = extract_key_prefix(&new_key);
    let now = Utc::now();

    tx.execute(
        "INSERT INTO api_keys (
            id, email, key_hash, key_prefix, key_name,
            generated_at, usage_count, is_active, tenant_id, provider_tenant_id, expires_at,
            oauth_family
        ) VALUES ($1, $2, $3, $4, $5, $6, 0, true, $7, $8, $9, $10)",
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
            &oauth_family as &(dyn tokio_postgres::types::ToSql + Sync),
        ],
    )
    .await
    .to_store_error()?;

    Ok(MintedKey { key: new_key, key_prefix, key_id: key_id.to_string(), expires_at })
}

/// Generate a new API key with explicit [`KeyOptions`].
pub async fn generate_api_key_with_options(
    store: &EndpointStore,
    email: &str,
    key_name: &str,
    explicit_tenant_id: Option<&str>,
    provider_tenant_id: Option<&str>,
    options: KeyOptions,
) -> Result<MintedKey, StoreError> {
    use crate::endpoint_store::tenant_management;

    let expires_at = resolve_expiry(Utc::now(), options.expires_in_secs, provider_tenant_id.is_some())?;

    // 1. Resolve billing tenant_id
    let tenant_id = if let Some(tid) = explicit_tenant_id {
        tid.to_string()
    } else {
        let tenant = tenant_management::get_default_tenant(store, email).await?;
        tenant.id
    };

    let mut client = store.get_conn(Some(&tenant_id)).await?;
    let tx = client.transaction().await.to_store_error()?;

    let key_id = Uuid::new_v4().to_string();
    let family = options.oauth_chain.then_some(key_id.as_str());
    let minted = insert_key(&tx, email, key_name, &tenant_id, provider_tenant_id, expires_at, family, &key_id).await?;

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

    Ok(minted)
}

// ── OAuth refresh: rotating a chain ───────────────────────────────────────────

/// What a refresh token claims, as the gateway verified it (signature, expiry).
#[derive(Debug, Clone)]
pub struct RefreshClaims<'a> {
    pub jti: &'a str,
    /// When the refresh token expires: its redemption row is kept until then.
    pub expires_at: chrono::DateTime<chrono::Utc>,
    pub email: &'a str,
    pub provider_tenant_id: Option<&'a str>,
    /// The chain: the id of its first key.
    pub family: &'a str,
    /// The key this refresh token was issued alongside, which it replaces.
    pub key_id: &'a str,
}

#[derive(Debug)]
pub enum RotateOutcome {
    Rotated(MintedKey),
    /// The token was already spent: the whole chain has been revoked.
    Replayed,
    /// The key it replaces is gone, revoked, or not the one the token names.
    KeyGone,
    /// The person may no longer connect to the workspace; the chain is revoked.
    NotAllowed(&'static str),
}

/// Revoke every key of a chain. Returns how many were still active.
async fn revoke_chain(client: &deadpool_postgres::Transaction<'_>, family: &str) -> Result<u64, StoreError> {
    client
        .execute(
            "UPDATE api_keys SET is_active = false
              WHERE (id = $1 OR oauth_family = $1) AND is_active = true",
            &[&family],
        )
        .await
        .to_store_error()
}

/// Spend a refresh token and rotate its chain: revoke the key it replaces and
/// mint the next, with `expires_in_secs`. One transaction, so a crash never
/// leaves the old key revoked without a new one, nor the token spent without
/// a rotation.
///
/// In order: the token is spent (a second presentation revokes the chain); the
/// person may still connect to the workspace (if not, the chain is revoked);
/// the key it replaces is still active and belongs to this chain, person and
/// workspace (a key revoked in the dashboard ends the connection).
pub async fn rotate_oauth_key(
    store: &EndpointStore,
    claims: &RefreshClaims<'_>,
    expires_in_secs: i64,
) -> Result<RotateOutcome, StoreError> {
    for (name, value) in [("jti", claims.jti), ("email", claims.email), ("family", claims.family), ("key_id", claims.key_id)] {
        if value.trim().is_empty() {
            return Err(StoreError::InvalidInput(format!("{} is required", name)));
        }
    }
    let now = Utc::now();
    let expires_at = resolve_expiry(now, Some(expires_in_secs), claims.provider_tenant_id.is_some())?;

    // Asked before the transaction: it reads on connections of its own.
    let refusal = match claims.provider_tenant_id {
        Some(ptid) => crate::endpoint_store::tenant_members::may_connect(store, ptid, claims.email).await?.err(),
        None => None,
    };

    let mut client = store.get_admin_conn().await?;
    let tx = client.transaction().await.to_store_error()?;
    tx.execute("SELECT set_config('app.bypass_rls', 'true', true)", &[])
        .await
        .to_store_error()?;

    let spent = tx
        .execute(
            "INSERT INTO oauth_code_redemptions (jti, expires_at) VALUES ($1, $2)
             ON CONFLICT (jti) DO NOTHING",
            &[&claims.jti, &claims.expires_at],
        )
        .await
        .to_store_error()?;
    if spent == 0 {
        let revoked = revoke_chain(&tx, claims.family).await?;
        tx.commit().await.to_store_error()?;
        app_log!(warn, email = %claims.email, family = %claims.family, revoked = revoked,
            "A refresh token was presented a second time: revoked its chain");
        return Ok(RotateOutcome::Replayed);
    }

    if let Some(reason) = refusal {
        revoke_chain(&tx, claims.family).await?;
        tx.commit().await.to_store_error()?;
        return Ok(RotateOutcome::NotAllowed(reason));
    }

    let old = tx
        .query_opt(
            "SELECT tenant_id, key_name FROM api_keys
              WHERE id = $1
                AND (id = $2 OR oauth_family = $2)
                AND LOWER(email) = LOWER($3)
                AND provider_tenant_id IS NOT DISTINCT FROM $4
                AND is_active = true
              FOR UPDATE",
            &[&claims.key_id, &claims.family, &claims.email, &claims.provider_tenant_id],
        )
        .await
        .to_store_error()?;
    let Some(old) = old else {
        // Spent all the same: the token is no use to anyone now.
        tx.commit().await.to_store_error()?;
        return Ok(RotateOutcome::KeyGone);
    };
    let tenant_id: Option<String> = old.get(0);
    let key_name: String = old.get(1);
    let tenant_id = tenant_id.ok_or_else(|| StoreError::InvalidInput("the key has no tenant".into()))?;

    tx.execute("UPDATE api_keys SET is_active = false WHERE id = $1", &[&claims.key_id])
        .await
        .to_store_error()?;

    let key_id = Uuid::new_v4().to_string();
    let minted = insert_key(
        &tx,
        claims.email,
        &key_name,
        &tenant_id,
        claims.provider_tenant_id,
        expires_at,
        Some(claims.family),
        &key_id,
    )
    .await?;

    tx.commit().await.to_store_error()?;
    Ok(RotateOutcome::Rotated(minted))
}

#[cfg(test)]
mod expiry_tests {
    use super::*;

    #[test]
    fn an_explicit_lifetime_wins_and_is_bounded() {
        let now = Utc::now();
        assert_eq!(resolve_expiry(now, Some(3600), true).unwrap(), Some(now + chrono::Duration::hours(1)));
        assert_eq!(resolve_expiry(now, Some(3600), false).unwrap(), Some(now + chrono::Duration::hours(1)));
        assert!(resolve_expiry(now, Some(0), false).is_err());
        assert!(resolve_expiry(now, Some(-5), true).is_err());
        assert!(resolve_expiry(now, Some(MAX_EXPIRES_IN_SECS + 1), true).is_err());
    }

    #[test]
    fn without_one_the_defaults_stay() {
        let now = Utc::now();
        assert_eq!(resolve_expiry(now, None, true).unwrap(), Some(now + chrono::Duration::days(365)));
        assert_eq!(resolve_expiry(now, None, false).unwrap(), None);
    }
}

/// Against a real database:
///   TEST_DATABASE_URL=postgres://app:app@localhost:55432/app \
///     cargo test --bin store -- --ignored --test-threads=1 oauth_chain
#[cfg(test)]
mod oauth_chain_db_tests {
    use super::*;

    async fn store() -> EndpointStore {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        EndpointStore::new(&url).await.expect("store")
    }

    fn claims<'a>(jti: &'a str, email: &'a str, family: &'a str, key_id: &'a str) -> RefreshClaims<'a> {
        RefreshClaims {
            jti,
            expires_at: Utc::now() + chrono::Duration::days(30),
            email,
            provider_tenant_id: None,
            family,
            key_id,
        }
    }

    /// A person and a workspace of their own for each test, so keys need no
    /// personal one.
    async fn person(store: &EndpointStore) -> (String, String) {
        let email = format!("chain-{}@example.com", Uuid::new_v4());
        let id = format!("t-{}", Uuid::new_v4());
        let c = store.get_admin_conn().await.unwrap();
        c.execute("INSERT INTO user_preferences (email) VALUES ($1)", &[&email]).await.unwrap();
        c.execute("INSERT INTO tenants (id, name) VALUES ($1, $1)", &[&id]).await.unwrap();
        (email, id)
    }

    async fn is_active(store: &EndpointStore, key_id: &str) -> bool {
        let c = store.get_admin_conn().await.unwrap();
        c.query_one("SELECT is_active FROM api_keys WHERE id = $1", &[&key_id]).await.unwrap().get(0)
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn oauth_chain_rotates_and_a_replay_revokes_it() {
        let store = store().await;
        let (email, tid) = person(&store).await;
        let first = generate_api_key_with_options(
            &store, &email, "MCP connector (api0-mcp)", Some(&tid), None,
            KeyOptions { expires_in_secs: Some(3600), oauth_chain: true },
        )
        .await
        .expect("first key");
        assert!(first.expires_at.is_some(), "an OAuth key is short-lived");
        let family = first.key_id.clone();

        let jti1 = Uuid::new_v4().to_string();
        let second = match rotate_oauth_key(&store, &claims(&jti1, &email, &family, &first.key_id), 3600).await.unwrap() {
            RotateOutcome::Rotated(k) => k,
            other => panic!("expected a rotation, got {:?}", other),
        };
        assert!(!is_active(&store, &first.key_id).await, "the replaced key is revoked");
        assert!(is_active(&store, &second.key_id).await);
        assert!(validate_api_key(&store, &second.key, None).await.unwrap().is_some());
        assert!(validate_api_key(&store, &first.key, None).await.unwrap().is_none());

        // The first refresh token, presented again: the chain goes.
        assert!(matches!(
            rotate_oauth_key(&store, &claims(&jti1, &email, &family, &first.key_id), 3600).await.unwrap(),
            RotateOutcome::Replayed
        ));
        assert!(!is_active(&store, &second.key_id).await, "a replay revokes the newest key too");

        // The act-for rule still parses with the refresh window in it.
        assert!(!tenant_may_act_for(&store, &tid, "nobody@example.com", &email).await.unwrap());

        // And the newest refresh token is no use now.
        let jti2 = Uuid::new_v4().to_string();
        assert!(matches!(
            rotate_oauth_key(&store, &claims(&jti2, &email, &family, &second.key_id), 3600).await.unwrap(),
            RotateOutcome::KeyGone
        ));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn oauth_chain_refuses_a_key_of_another_chain_or_person() {
        let store = store().await;
        let (email, tid) = person(&store).await;
        let opts = KeyOptions { expires_in_secs: Some(3600), oauth_chain: true };
        let a = generate_api_key_with_options(&store, &email, "a", Some(&tid), None, opts).await.unwrap();
        let b = generate_api_key_with_options(&store, &email, "b", Some(&tid), None, opts).await.unwrap();

        let jti = Uuid::new_v4().to_string();
        assert!(matches!(
            rotate_oauth_key(&store, &claims(&jti, &email, &a.key_id, &b.key_id), 3600).await.unwrap(),
            RotateOutcome::KeyGone
        ));
        let jti = Uuid::new_v4().to_string();
        assert!(matches!(
            rotate_oauth_key(&store, &claims(&jti, "someone@example.com", &a.key_id, &a.key_id), 3600).await.unwrap(),
            RotateOutcome::KeyGone
        ));
        assert!(is_active(&store, &a.key_id).await && is_active(&store, &b.key_id).await);
    }
}
