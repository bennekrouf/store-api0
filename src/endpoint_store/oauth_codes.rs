// src/endpoint_store/oauth_codes.rs
//
// Single use for the gateway's OAuth authorization codes.
//
// A code is a signed JWT and carries everything the exchange needs; the store
// holds only the fact that it has been spent. See `oauth_code_redemptions` in
// sql/schema.sql.

use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::{EndpointStore, StoreError};

/// Record that the code `jti` has been exchanged.
///
/// Returns `true` the first time and `false` for every attempt after, so the
/// caller can refuse a replay. The check and the record are one statement:
/// two concurrent exchanges of the same code cannot both see "unused".
pub async fn redeem_code(store: &EndpointStore, jti: &str) -> Result<bool, StoreError> {
    if jti.trim().is_empty() {
        return Err(StoreError::InvalidInput("jti is required".into()));
    }

    let client = store.get_admin_conn().await?;

    // Opportunistic sweep. Codes expire after five minutes; a row older than
    // fifteen guards nothing. A spent refresh token's row says when it expires
    // (api_key_management::rotate_oauth_key) and is kept until then.
    let _ = client
        .execute(
            "DELETE FROM oauth_code_redemptions
              WHERE COALESCE(expires_at, redeemed_at + INTERVAL '15 minutes') < NOW()",
            &[],
        )
        .await;

    let inserted = client
        .execute(
            "INSERT INTO oauth_code_redemptions (jti) VALUES ($1)
             ON CONFLICT (jti) DO NOTHING",
            &[&jti],
        )
        .await
        .to_store_error()?;

    Ok(inserted == 1)
}

/// Against a real database, like the other SQL-backed rules:
///   TEST_DATABASE_URL=postgres://app:app@localhost:55432/app \
///     cargo test --bin store -- --ignored a_code_is_redeemed_once
#[cfg(test)]
mod db_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn a_code_is_redeemed_once() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");

        let jti = uuid::Uuid::new_v4().to_string();
        assert!(redeem_code(&store, &jti).await.unwrap(), "first exchange is allowed");
        assert!(!redeem_code(&store, &jti).await.unwrap(), "a replay is refused");

        let other = uuid::Uuid::new_v4().to_string();
        assert!(redeem_code(&store, &other).await.unwrap(), "codes do not share a slot");

        assert!(matches!(redeem_code(&store, " ").await, Err(StoreError::InvalidInput(_))));
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn a_spent_refresh_token_outlives_the_code_sweep() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let c = store.get_admin_conn().await.unwrap();

        // Spent an hour ago: a code's row would be swept, a refresh token's stays.
        let refresh = uuid::Uuid::new_v4().to_string();
        let code = uuid::Uuid::new_v4().to_string();
        c.execute(
            "INSERT INTO oauth_code_redemptions (jti, redeemed_at, expires_at)
             VALUES ($1, NOW() - INTERVAL '1 hour', NOW() + INTERVAL '29 days')",
            &[&refresh],
        ).await.unwrap();
        c.execute(
            "INSERT INTO oauth_code_redemptions (jti, redeemed_at) VALUES ($1, NOW() - INTERVAL '1 hour')",
            &[&code],
        ).await.unwrap();

        redeem_code(&store, &uuid::Uuid::new_v4().to_string()).await.unwrap(); // sweeps

        let left = |jti: String| {
            let c = &c;
            async move {
                c.query_one("SELECT COUNT(*) FROM oauth_code_redemptions WHERE jti = $1", &[&jti])
                    .await.unwrap().get::<_, i64>(0)
            }
        };
        assert_eq!(left(refresh.clone()).await, 1, "a replay is still recognised");
        assert_eq!(left(code).await, 0, "an old code row is swept");
        assert!(!redeem_code(&store, &refresh).await.unwrap());
    }
}
