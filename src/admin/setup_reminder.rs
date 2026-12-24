// src/admin/setup_reminder.rs
//
// People who signed in on api0 and stopped before the setup saved anything.
// They have no workspace: it is created by the first thing they save (an API
// import, or the setup's sign-in and access choices). Their email is kept from
// the sign-in (person_sources, user_preferences), and they get one email.
//
// Someone who has a workspace but never called a tool is the nudge's business
// (run_engagement_schedulers in main.rs), not this one's.

use crate::app_log;
use crate::email::{send_async, EmailKind};
use crate::endpoint_store::EndpointStore;
use std::sync::Arc;

/// Claims everyone due and returns their emails. Marked in the same statement
/// that selects them, so nobody is ever emailed twice.
///
/// Due: last signed in on api0 between one and fourteen days ago. A day leaves
/// time to come back alone; past two weeks the email would come out of the
/// blue, which also keeps the first run from writing to every old account. Any
/// membership rules them out, a consumer's included: they use somebody else's
/// workspace and have none to set up.
const CLAIM_DUE: &str = "UPDATE person_sources ps SET setup_reminder_sent_at = NOW()
      WHERE ps.setup_reminder_sent_at IS NULL
        AND (ps.seen->>'api0')::timestamptz < NOW() - INTERVAL '1 day'
        AND (ps.seen->>'api0')::timestamptz > NOW() - INTERVAL '14 days'
        AND NOT EXISTS (SELECT 1 FROM tenant_users tu WHERE lower(tu.email) = ps.email)
        AND NOT EXISTS (SELECT 1 FROM user_preferences up
                          JOIN tenants t ON t.id = up.default_tenant_id
                         WHERE lower(up.email) = ps.email)
  RETURNING ps.email";

async fn claim_due(store: &EndpointStore) -> Result<Vec<String>, String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    let rows = client.query(CLAIM_DUE, &[]).await.map_err(|e| e.to_string())?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// Daily, with the other engagement emails.
pub async fn send_due(store: &Arc<EndpointStore>) {
    match claim_due(store).await {
        Ok(emails) => {
            app_log!(info, "[scheduler] Unfinished setups to email: {}", emails.len());
            for email in emails {
                send_async(Arc::clone(store), email, EmailKind::SetupUnfinished);
            }
        }
        Err(e) => app_log!(error, "[scheduler] Unfinished setups not read: {}", e),
    }
}

/// Against a real database — see tenant_members::db_tests for how to run.
#[cfg(test)]
mod db_tests {
    use super::*;
    use crate::endpoint_store::tenant_management::get_or_create_personal_tenant;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn only_a_recent_sign_in_without_a_workspace_is_due_and_only_once() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let run = uuid::Uuid::new_v4().simple().to_string();
        let who = |name: &str| format!("{name}-{run}@example.com");
        let c = store.get_admin_conn().await.unwrap();
        for (name, via, days) in [
            ("stopped", "api0", 2),
            ("finished", "api0", 2),
            ("today", "api0", 0),
            ("old", "api0", 40),
            ("elsewhere", "some-site", 2),
        ] {
            c.execute(
                "INSERT INTO person_sources (email, seen)
                 VALUES ($1, jsonb_build_object($2::text, NOW() - make_interval(days => $3)))",
                &[&who(name), &via, &days],
            )
            .await
            .unwrap();
        }
        get_or_create_personal_tenant(&store, &who("finished")).await.unwrap();

        let ours = |emails: Vec<String>| emails.into_iter().filter(|e| e.contains(&run)).collect::<Vec<_>>();
        assert_eq!(ours(claim_due(&store).await.unwrap()), vec![who("stopped")]);
        assert!(ours(claim_due(&store).await.unwrap()).is_empty(), "one email, never a second");
    }
}
