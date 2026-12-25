// What a person set on an endpoint, and an import or edit must not undo.
//
// A re-import and a group edit delete the group's endpoints and create them
// again. Without this, that switched identity forwarding back to whatever the
// new rows defaulted to, and turned back on everything the kill switch had
// turned off.
//
// It also holds the default for a *new* endpoint: api0's identity headers (the
// caller's email and workspace ids) go only to first-party hosts unless the
// workspace says `forward_identity: true`.

use crate::admin::tenant_overview::{first_party_hosts, host_of, is_first_party};
use crate::endpoint_store::db_helpers::ResultExt;
use crate::endpoint_store::kill_switch::tool_name_of;
use crate::endpoint_store::StoreError;
use chrono::{DateTime, Utc};
use tokio_postgres::GenericClient;

/// `forward_identity` for a new endpoint that states nothing: on for a
/// first-party host, off for anything else, including a base with no readable
/// host.
pub(crate) fn default_forward_identity(base: &str, own: &[String]) -> bool {
    host_of(base).is_some_and(|h| is_first_party(&h, own))
}

/// The value to store for a new endpoint.
pub(crate) fn new_forward_identity(stated: Option<bool>, base: &str) -> bool {
    stated.unwrap_or_else(|| default_forward_identity(base, &first_party_hosts()))
}

type Stamp = (Option<DateTime<Utc>>, Option<String>);

struct Endpoint {
    tool: String,
    url: (String, String, String),
    forward: Option<bool>,
    off: Stamp,
}

#[derive(Default)]
pub(crate) struct Carried {
    groups: Vec<(String, Stamp)>,
    endpoints: Vec<Endpoint>,
}

fn group_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn url_key(verb: &str, base: &str, path: &str) -> (String, String, String) {
    (verb.trim().to_uppercase(), base.trim().to_string(), path.trim().to_string())
}

impl Carried {
    fn find(&self, tool: &str, url: &(String, String, String)) -> Option<&Endpoint> {
        // The same call first, so a reworded endpoint keeps its settings; then
        // the same tool name, so a moved one does.
        self.endpoints
            .iter()
            .find(|e| &e.url == url)
            .or_else(|| self.endpoints.iter().find(|e| e.tool == tool))
    }

    fn group_off(&self, name: &str) -> Option<&Stamp> {
        let key = group_key(name);
        self.groups.iter().find(|(n, s)| *n == key && s.0.is_some()).map(|(_, s)| s)
    }
}

/// Read the settings of these groups, before they are deleted.
pub(crate) async fn snapshot<C: GenericClient>(
    client: &C,
    group_ids: &[String],
) -> Result<Carried, StoreError> {
    let groups = client
        .query(
            "SELECT name, disabled_at, disabled_by FROM api_groups WHERE id = ANY($1)",
            &[&group_ids],
        )
        .await
        .to_store_error()?
        .iter()
        .map(|r| (group_key(r.get(0)), (r.get(1), r.get(2))))
        .collect();
    let endpoints = client
        .query(
            "SELECT g.name, e.text, e.verb, e.base, e.path, e.forward_identity,
                    e.disabled_at, e.disabled_by
               FROM endpoints e JOIN api_groups g ON g.id = e.group_id
              WHERE g.id = ANY($1)",
            &[&group_ids],
        )
        .await
        .to_store_error()?
        .iter()
        .map(|r| Endpoint {
            tool: tool_name_of(r.get(0), r.get(1)),
            url: url_key(r.get(2), r.get(3), r.get(4)),
            forward: r.get(5),
            off: (r.get(6), r.get(7)),
        })
        .collect();
    Ok(Carried { groups, endpoints })
}

/// Put the settings back on the re-created group. `stated` holds the ids of the
/// endpoints whose `forward_identity` the request set itself: those keep it.
pub(crate) async fn restore<C: GenericClient>(
    client: &C,
    group_id: &str,
    carried: &Carried,
    stated: &[String],
) -> Result<(), StoreError> {
    let Some(group) = client
        .query_opt("SELECT name FROM api_groups WHERE id = $1", &[&group_id])
        .await
        .to_store_error()?
    else {
        return Ok(());
    };
    let name: String = group.get(0);
    if let Some((at, by)) = carried.group_off(&name) {
        client
            .execute(
                "UPDATE api_groups SET disabled_at = $2, disabled_by = $3 WHERE id = $1",
                &[&group_id, at, by],
            )
            .await
            .to_store_error()?;
    }
    let rows = client
        .query("SELECT id, text, verb, base, path FROM endpoints WHERE group_id = $1", &[&group_id])
        .await
        .to_store_error()?;
    for r in rows {
        let id: String = r.get(0);
        let url = url_key(r.get(2), r.get(3), r.get(4));
        let Some(old) = carried.find(&tool_name_of(&name, r.get(1)), &url) else {
            continue;
        };
        if !stated.contains(&id) {
            // As it was, NULL included: NULL still means forwarded.
            client
                .execute("UPDATE endpoints SET forward_identity = $2 WHERE id = $1", &[&id, &old.forward])
                .await
                .to_store_error()?;
        }
        if old.off.0.is_some() {
            client
                .execute(
                    "UPDATE endpoints SET disabled_at = $2, disabled_by = $3 WHERE id = $1",
                    &[&id, &old.off.0, &old.off.1],
                )
                .await
                .to_store_error()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_goes_only_to_first_party_hosts_unless_stated() {
        let own = vec!["api0.ai".to_string()];
        assert!(!default_forward_identity("https://api.example.com/v1", &own));
        assert!(!default_forward_identity("https://api0.ai.example.com", &own));
        assert!(!default_forward_identity("https://{domain}/v1", &own));
        assert!(!default_forward_identity("", &own));
        assert!(default_forward_identity("https://gateway.api0.ai", &own));
        assert!(default_forward_identity("http://localhost:8080", &own));
    }

    fn endpoint(tool: &str, path: &str) -> Endpoint {
        Endpoint {
            tool: tool.into(),
            url: url_key("get", "https://x.com", path),
            forward: Some(true),
            off: (Some(Utc::now()), Some("eve@x.io".into())),
        }
    }

    #[test]
    fn a_recreated_endpoint_is_matched_by_its_call_then_its_name() {
        let carried = Carried { groups: vec![], endpoints: vec![endpoint("a-list", "/a"), endpoint("a-get", "/b")] };
        let by_url = carried.find("a-renamed", &url_key("GET", "https://x.com", "/b")).unwrap();
        assert_eq!(by_url.tool, "a-get");
        let by_name = carried.find("a-list", &url_key("GET", "https://x.com", "/moved")).unwrap();
        assert_eq!(by_name.tool, "a-list");
        assert!(carried.find("other", &url_key("GET", "https://x.com", "/z")).is_none());
    }
}
