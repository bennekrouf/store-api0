// Whether one endpoint receives the caller's identity (`forward_identity`): the
// dashboard's "Send caller identity" switch. Read by any member, changed by an
// owner or admin, and recorded in the same audit trail as the kill switch.

use crate::app_log;
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::kill_switch::{can_change, caller, tool_name_of, SwitchError};
use crate::endpoint_store::{EndpointStore, StoreError};

/// Each endpoint of the caller's workspace, by id, and whether it is sent the
/// identity headers. Unset means it is, as the gateway reads it.
pub async fn status(store: &EndpointStore, email: &str) -> Result<serde_json::Value, StoreError> {
    let c = caller(store, email).await?;
    let client = store.get_admin_conn().await?;
    let endpoints: serde_json::Map<String, serde_json::Value> = client
        .query(
            "SELECT e.id, COALESCE(e.forward_identity, true)
               FROM endpoints e JOIN api_groups g ON g.id = e.group_id
              WHERE g.tenant_id = $1",
            &[&c.tenant_id],
        )
        .await
        .to_store_error()?
        .iter()
        .map(|r| (r.get::<_, String>(0), serde_json::Value::Bool(r.get(1))))
        .collect();
    Ok(serde_json::json!({
        "success": true,
        "can_change": can_change(&c.role),
        "endpoints": endpoints,
    }))
}

/// Switch it for one endpoint. The endpoint, its imported tool and the audit
/// row change together, so the next call already follows the new setting.
pub async fn set(
    store: &EndpointStore,
    email: &str,
    endpoint_id: &str,
    forward: bool,
) -> Result<serde_json::Value, SwitchError> {
    let c = caller(store, email).await?;
    if !can_change(&c.role) {
        return Err(SwitchError::Forbidden(
            "Only a workspace owner or admin can change whether an endpoint receives the caller's identity".into(),
        ));
    }
    let actor = email.trim().to_lowercase();

    let mut client = store.get_admin_conn().await?;
    let tx = client.transaction().await?;
    let row = tx
        .query_opt(
            "SELECT g.name, e.text, COALESCE(e.forward_identity, true)
               FROM endpoints e JOIN api_groups g ON g.id = e.group_id
              WHERE e.id = $1 AND g.tenant_id = $2
                FOR UPDATE OF e",
            &[&endpoint_id, &c.tenant_id],
        )
        .await?
        .ok_or_else(|| SwitchError::NotFound("No such endpoint in this workspace".into()))?;
    let (group, text): (String, String) = (row.get(0), row.get(1));
    if row.get::<_, bool>(2) == forward {
        tx.rollback().await?;
        return Ok(serde_json::json!({ "success": true, "changed": false }));
    }

    tx.execute("UPDATE endpoints SET forward_identity = $2 WHERE id = $1", &[&endpoint_id, &forward])
        .await?;
    // The gateway calls through the tool row when there is one.
    tx.execute(
        "UPDATE mcp_tools SET forward_identity = $3, updated_at = NOW()
          WHERE tenant_id = $1 AND tool_name = $2",
        &[&c.tenant_id, &tool_name_of(&group, &text), &forward],
    )
    .await?;
    tx.execute(
        "INSERT INTO endpoint_switch_audit (tenant_id, actor_email, action, scope, target_id, target_name)
         VALUES ($1, $2, $3, 'endpoint', $4, $5)",
        &[
            &c.tenant_id,
            &actor,
            &(if forward { "identity_on" } else { "identity_off" }),
            &endpoint_id,
            &format!("{} / {}", group, text),
        ],
    )
    .await?;
    tx.commit().await?;

    app_log!(warn, tenant_id = %c.tenant_id, actor = %actor, forward = forward,
        "Caller identity forwarding changed");
    Ok(serde_json::json!({ "success": true, "changed": true }))
}
