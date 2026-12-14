// src/admin/security_map.rs
//
// A workspace's security setup as a map, for its owners and admins.
//
//   GET /api/user/security-map?email=…
//     → { tenant_id, tenant_name, generated_at, audit_generated_at, nodes: [Node], edges: [Edge] }
//
// Four columns, left to right: who calls (AI clients, chat bots, API keys), the
// workspace and how people sign in to it, the connections api0 calls through,
// and the applications the tools reach. Each node carries what is set on it and
// the findings about it: the security audit's checks, attached to the node they
// are about, plus a few that only make sense on the map (a connection missing
// its secret, a tool naming a connection that does not exist).
//
// Nothing secret leaves here. Secrets are reported as saved or missing; IDs and
// key prefixes are cut to their first characters, so a screenshot of the map
// gives nothing away. Emails are shown whole: the admin already sees them in the
// member list, and "which account is used" is what the map is for.
//
// `build` holds every rule and touches no database, so it is tested on its own.

use crate::admin::security_audit::{
    collect, evaluate, failed, refuse_non_editor, AuditQuery, ACCESS_TAB, CONNECTIONS_TAB, PROFILE_TAB,
};
use crate::admin::tenant_overview::{first_party_hosts, host_of, is_first_party, ToolRow};
use crate::app_log;
use crate::endpoint_store::api_key_management::REACHES_TENANT;
use crate::endpoint_store::tenant_management::get_default_tenant;
use crate::endpoint_store::EndpointStore;
use crate::middleware::internal_secret::require_internal_secret;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Characters of an ID or a key shown before the ellipsis.
const SHOWN: usize = 4;
/// Longest list a node's facts spell out; the rest is counted.
const LISTED: usize = 10;
/// Audit checks the gateway adds after probing; read from the last saved run.
const PROBE_CHECKS: &[&str] = &["valid_https", "refuses_anonymous"];

const OAUTH_MODES: &[&str] = &["per_user_oauth", "client_credentials"];
const PERSONAL_MODES: &[&str] = &["per_user_oauth", "per_user"];

// ── What the map is drawn from ────────────────────────────────────────────────

pub(crate) struct Conn {
    pub name: String,
    pub mode: String,
    pub token_url: Option<String>,
    pub authorize_url: Option<String>,
    pub client_id: Option<String>,
    pub has_secret: bool,
    pub scope: Option<String>,
    pub scheme: Option<String>,
    /// A static bearer token or fixed headers are stored.
    pub has_shared_token: bool,
    /// A service-account key of the tenant's own is stored.
    pub has_sa_key: bool,
}

pub(crate) struct Key {
    pub name: String,
    pub prefix: String,
    pub owner: String,
    /// `YYYY-MM-DD`, or `None` when never used.
    pub last_used: Option<String>,
}

pub(crate) struct Channel {
    pub channel: String,
    pub reference: String,
    pub display: String,
    pub label: String,
}

/// A person's credential on a connection.
pub(crate) struct PersonCred {
    pub email: String,
    pub connection: String,
    /// The account the provider named, when it was recorded.
    pub account: Option<String>,
}

pub(crate) struct MapFacts {
    pub connector_id: Option<String>,
    pub idp_issuer: Option<String>,
    pub idp_client_id: Option<String>,
    pub idp_secret: bool,
    pub google_client_id: Option<String>,
    pub allow_api0: bool,
    /// With api0 sign-in, only members and invited people.
    pub api0_members_only: bool,
    /// `(email, role)`.
    pub members: Vec<(String, String)>,
    /// `(channel, email)`.
    pub links: Vec<(String, String)>,
    pub keys: Vec<Key>,
    pub channels: Vec<Channel>,
    pub connections: Vec<Conn>,
    pub people: Vec<PersonCred>,
    pub tools: Vec<ToolRow>,
    pub own_hosts: Vec<String>,
}

// ── What the map is made of ───────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Fact {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Finding {
    /// `audit` for a security-audit check, `map` for one only the map makes.
    pub source: &'static str,
    pub id: String,
    pub status: String,
    pub severity: Option<String>,
    pub title: String,
    pub detail: String,
    pub action: Option<String>,
    pub items: Vec<String>,
    pub link: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Node {
    pub id: String,
    /// `callers`, `workspace`, `connections` or `applications`.
    pub column: &'static str,
    pub kind: &'static str,
    pub title: String,
    pub subtitle: String,
    pub facts: Vec<Fact>,
    pub findings: Vec<Finding>,
    /// `ok`, `review` or `blocking`, from the worst finding.
    pub status: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Edge {
    pub from: String,
    pub to: String,
    pub label: String,
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub(crate) struct Map {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

impl Map {
    fn add(&mut self, node: Node) {
        self.nodes.push(node);
    }

    fn node_mut(&mut self, id: &str) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    fn has(&self, id: &str) -> bool {
        self.nodes.iter().any(|n| n.id == id)
    }

    fn link(&mut self, from: &str, to: &str, label: impl Into<String>) {
        self.edges.push(Edge { from: from.into(), to: to.into(), label: label.into() });
    }

    fn attach(&mut self, id: &str, finding: Finding) {
        if let Some(n) = self.node_mut(id) {
            if !n.findings.iter().any(|f| f.id == finding.id) {
                n.findings.push(finding);
            }
        }
    }
}

fn node(id: impl Into<String>, column: &'static str, kind: &'static str, title: impl Into<String>, subtitle: impl Into<String>) -> Node {
    Node {
        id: id.into(),
        column,
        kind,
        title: title.into(),
        subtitle: subtitle.into(),
        facts: vec![],
        findings: vec![],
        status: "ok",
    }
}

fn fact(n: &mut Node, label: &str, value: impl Into<String>) {
    let value = value.into();
    if !value.trim().is_empty() {
        n.facts.push(Fact { label: label.into(), value });
    }
}

fn map_finding(id: &str, severity: &str, title: &str, detail: impl Into<String>, action: &str, link: Option<&str>) -> Finding {
    Finding {
        source: "map",
        id: id.into(),
        status: "action".into(),
        severity: Some(severity.into()),
        title: title.into(),
        detail: detail.into(),
        action: Some(action.into()),
        items: vec![],
        link: link.map(str::to_string),
    }
}

// ── Masking ───────────────────────────────────────────────────────────────────

/// The first characters of an ID, so it can be recognised but not used.
pub(crate) fn short(id: &str) -> String {
    let id = id.trim();
    if id.is_empty() {
        return String::new();
    }
    let head: String = id.chars().take(SHOWN).collect();
    if head.chars().count() == id.chars().count() && id.chars().count() <= SHOWN {
        // Too short to cut without giving all of it away.
        return "…".into();
    }
    format!("{head}…")
}

fn is_guid(v: &str) -> bool {
    let v = v.trim();
    let parts: Vec<&str> = v.split('-').collect();
    parts.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The directory of a Microsoft address (`login.microsoftonline.com/<dir>/…`).
fn ms_directory(url: &str) -> Option<String> {
    let lower = url.to_lowercase();
    let rest = lower.split("login.microsoftonline.com/").nth(1)?;
    let dir = rest.split('/').next()?.trim();
    (!dir.is_empty()).then(|| dir.to_string())
}

fn is_microsoft(c: &Conn) -> bool {
    [&c.token_url, &c.authorize_url]
        .iter()
        .any(|u| u.as_deref().is_some_and(|u| u.to_lowercase().contains("login.microsoftonline.com")))
}

fn saved(yes: bool) -> &'static str {
    if yes {
        "saved"
    } else {
        "missing"
    }
}

fn listed(items: impl Iterator<Item = String>) -> String {
    let all: Vec<String> = items.collect();
    let shown = all.iter().take(LISTED).cloned().collect::<Vec<_>>().join(", ");
    if all.len() > LISTED {
        format!("{shown} and {} more", all.len() - LISTED)
    } else {
        shown
    }
}

fn mode_label(mode: &str) -> &'static str {
    match mode {
        "per_user_oauth" => "Each person signs in (OAuth)",
        "per_user" => "Each person's own token",
        "client_credentials" => "One service identity (OAuth)",
        "header_injection" => "Shared headers",
        "static_bearer" => "One shared token",
        "google_sa" => "Signed identity token",
        _ => "No credential",
    }
}

fn channel_title(channel: &str) -> String {
    match channel {
        "teams" => "Teams bot".into(),
        "telegram" => "Telegram bot".into(),
        "whatsapp" => "WhatsApp number".into(),
        other => format!("{} bot", other),
    }
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{} {}", n, if n == 1 { one } else { many })
}

// ── Building the map ──────────────────────────────────────────────────────────

const WORKSPACE: &str = "workspace";
const MCP: &str = "caller:mcp";
const KEYS: &str = "caller:keys";

fn conn_id(name: &str) -> String {
    format!("conn:{name}")
}

fn app_id(host: &str) -> String {
    format!("app:{host}")
}

fn tool_host(t: &ToolRow) -> String {
    host_of(&t.url).unwrap_or_else(|| "(address not set)".into())
}

fn tool_connection(t: &ToolRow) -> String {
    t.connection.as_deref().map(str::trim).filter(|c| !c.is_empty()).unwrap_or("default").to_lowercase()
}

/// How people sign in, in words, and whether anyone can.
fn sign_in_method(m: &MapFacts) -> &'static str {
    if m.idp_issuer.is_some() {
        if m.idp_issuer.as_deref().is_some_and(|i| i.contains("login.microsoftonline.com")) {
            "Microsoft Entra ID"
        } else {
            "Your identity provider"
        }
    } else if m.google_client_id.is_some() {
        "Google Workspace"
    } else if m.allow_api0 && m.api0_members_only {
        "api0 accounts, members only"
    } else if m.allow_api0 {
        "api0 accounts"
    } else {
        "Not set up"
    }
}

pub(crate) fn build(m: &MapFacts, checks: &[Value]) -> Map {
    let mut map = Map::default();
    let method = sign_in_method(m);
    let members: BTreeSet<String> = m.members.iter().map(|(e, _)| e.to_lowercase()).collect();

    // ── Who calls ───────────────────────────────────────────────────────────
    let mut mcp = node(MCP, "callers", "mcp", "Claude and MCP clients", format!("OAuth 2.1 · {}", method));
    fact(&mut mcp, "Connector ID", m.connector_id.as_deref().map(short).unwrap_or_default());
    fact(&mut mcp, "Sign-in", method);
    if m.connector_id.is_none() {
        mcp.findings.push(map_finding(
            "no_connector",
            "medium",
            "No connector ID",
            "This workspace is not registered as a connector, so Claude and other MCP clients cannot add it.",
            "Finish the setup wizard to register the connector.",
            None,
        ));
    }
    map.add(mcp);
    map.link(MCP, WORKSPACE, "OAuth 2.1");

    for ch in &m.channels {
        let id = format!("caller:{}", ch.channel);
        let linked: Vec<String> =
            m.links.iter().filter(|(c, _)| c == &ch.channel).map(|(_, e)| e.clone()).collect();
        let subtitle = if !ch.label.is_empty() { ch.label.clone() } else if !ch.display.is_empty() { ch.display.clone() } else { plural(linked.len(), "linked person", "linked people") };
        let mut n = node(&id, "callers", "channel", channel_title(&ch.channel), subtitle);
        fact(&mut n, if ch.channel == "whatsapp" { "Number ID" } else { "Bot ID" }, short(&ch.reference));
        fact(&mut n, "Name", &ch.display);
        fact(&mut n, "Linked people", format!("{} of {} members", linked.len(), members.len()));
        fact(&mut n, "Linked accounts", listed(linked.iter().cloned()));
        if linked.is_empty() {
            n.findings.push(map_finding(
                "nobody_linked",
                "low",
                "Nobody has linked their account",
                "The bot answers nobody until a person links their chat account to api0.",
                "Each person gets a code under the gear → Profile → Linked messaging, and sends it to the bot.",
                Some(PROFILE_TAB),
            ));
        }
        map.add(n);
        map.link(&id, WORKSPACE, "account link");
    }

    if !m.keys.is_empty() {
        let mut n = node(KEYS, "callers", "keys", "API keys", plural(m.keys.len(), "active key", "active keys"));
        for k in &m.keys {
            let used = k.last_used.as_deref().map(|d| format!("last used {d}")).unwrap_or_else(|| "never used".into());
            fact(&mut n, &k.name, format!("{}… · {} · {}", k.prefix.trim_end_matches('…'), k.owner, used));
        }
        map.add(n);
        map.link(KEYS, WORKSPACE, "API key");
    }

    // ── The workspace ───────────────────────────────────────────────────────
    let admins: Vec<String> =
        m.members.iter().filter(|(_, r)| r == "owner" || r == "admin").map(|(e, _)| e.clone()).collect();
    let mut ws = node(WORKSPACE, "workspace", "workspace", "Workspace", format!("{} · {}", plural(m.members.len(), "member", "members"), method));
    fact(&mut ws, "Sign-in", method);
    if let Some(issuer) = &m.idp_issuer {
        match ms_directory(issuer) {
            Some(dir) => fact(&mut ws, "Directory", short(&dir)),
            None => fact(&mut ws, "Issuer", host_of(issuer).unwrap_or_default()),
        }
        fact(&mut ws, "Sign-in app", m.idp_client_id.as_deref().map(short).unwrap_or_else(|| "missing".into()));
        fact(&mut ws, "Sign-in secret", saved(m.idp_secret));
    }
    if let Some(g) = &m.google_client_id {
        fact(&mut ws, "Google client", short(g));
    }
    if m.allow_api0 {
        fact(&mut ws, "Open to any api0 account", if m.api0_members_only { "no, members only" } else { "yes" });
    }
    fact(&mut ws, "Owners and admins", listed(admins.iter().cloned()));
    fact(&mut ws, "Members", m.members.len().to_string());
    let linked_people: BTreeSet<&String> = m.links.iter().map(|(_, e)| e).collect();
    if !m.channels.is_empty() {
        fact(&mut ws, "Linked chat accounts", linked_people.len().to_string());
    }
    if method == "Not set up" {
        ws.findings.push(map_finding(
            "no_sign_in",
            "high",
            "No sign-in method",
            "Nobody can connect from Claude or another AI client: api0 refuses to sign anyone in to this workspace.",
            "Run the setup wizard and choose where your people's accounts live.",
            Some(ACCESS_TAB),
        ));
    }
    if m.idp_issuer.is_some() && (m.idp_client_id.is_none() || !m.idp_secret) {
        ws.findings.push(map_finding(
            "sign_in_incomplete",
            "high",
            "Sign-in is not fully set up",
            "Your identity provider is named, but its application ID or secret is missing, so sign-in fails.",
            "Reopen the setup wizard and enter the application's ID and secret again.",
            Some(ACCESS_TAB),
        ));
    }
    map.add(ws);

    // ── Connections ─────────────────────────────────────────────────────────
    let mut tools_by_conn: BTreeMap<String, Vec<&ToolRow>> = BTreeMap::new();
    for t in &m.tools {
        tools_by_conn.entry(tool_connection(t)).or_default().push(t);
    }

    for c in &m.connections {
        let name = c.name.to_lowercase();
        let id = conn_id(&name);
        let mode = if c.mode.trim().is_empty() { "none" } else { c.mode.as_str() };
        let mut n = node(&id, "connections", "connection", &c.name, mode);
        fact(&mut n, "Access", mode_label(mode));
        let people: Vec<&PersonCred> = m.people.iter().filter(|p| p.connection == name).collect();

        if OAUTH_MODES.contains(&mode) {
            if mode == "per_user_oauth" {
                fact(&mut n, "Sign-in page", c.authorize_url.as_deref().and_then(host_of).unwrap_or_else(|| "missing".into()));
            }
            fact(&mut n, "Token endpoint", c.token_url.as_deref().and_then(host_of).unwrap_or_else(|| "missing".into()));
            if let Some(dir) = c.token_url.as_deref().and_then(ms_directory) {
                fact(&mut n, "Directory", short(&dir));
            }
            fact(&mut n, "Client ID", c.client_id.as_deref().map(short).unwrap_or_else(|| "missing".into()));
            fact(&mut n, "Client secret", saved(c.has_secret));
            fact(&mut n, "Scope", c.scope.clone().unwrap_or_default());

            let mut missing = vec![];
            if c.token_url.is_none() {
                missing.push("token endpoint");
            }
            if mode == "per_user_oauth" && c.authorize_url.is_none() {
                missing.push("sign-in page");
            }
            if c.client_id.is_none() {
                missing.push("client ID");
            }
            if !c.has_secret {
                missing.push("client secret");
            }
            if !missing.is_empty() {
                n.findings.push(map_finding(
                    "connection_incomplete",
                    "high",
                    "Connection settings are missing",
                    format!("Missing: {}. Calls through this connection fail or go out without a credential.", missing.join(", ")),
                    "Edit this connection in Security → Connections and fill in what is missing.",
                    Some(CONNECTIONS_TAB),
                ));
            }
            if is_microsoft(c) && c.client_id.as_deref().is_some_and(|id| !is_guid(id)) {
                n.findings.push(map_finding(
                    "client_id_not_guid",
                    "high",
                    "The client ID is not a Microsoft application ID",
                    "Microsoft application IDs look like 00000000-0000-0000-0000-000000000000. This one does not: a secret may have been pasted in the Client ID field.",
                    "Copy the Application (client) ID from the app's Overview page in Entra, and replace the secret if it was exposed.",
                    Some(CONNECTIONS_TAB),
                ));
            }
        }
        match mode {
            "per_user" => fact(&mut n, "Token format", c.scheme.clone().unwrap_or_else(|| "bearer".into())),
            "static_bearer" | "header_injection" => {
                fact(&mut n, "Shared token", saved(c.has_shared_token));
                if !c.has_shared_token {
                    n.findings.push(map_finding(
                        "shared_token_missing",
                        "high",
                        "The shared token is missing",
                        "This connection should send a shared token, but none is saved, so calls go out without one.",
                        "Enter the token again in the setup wizard or Security → Connections.",
                        Some(CONNECTIONS_TAB),
                    ));
                }
            }
            "google_sa" => fact(&mut n, "Signed by", if c.has_sa_key { "your service account" } else { "api0" }),
            _ => {}
        }
        if PERSONAL_MODES.contains(&mode) {
            fact(&mut n, "People connected", format!("{} of {} members", people.len(), members.len()));
            fact(
                &mut n,
                "Connected as",
                listed(people.iter().map(|p| match &p.account {
                    Some(a) if !a.eq_ignore_ascii_case(&p.email) => format!("{} → {}", p.email, a),
                    _ => p.email.clone(),
                })),
            );
            if people.is_empty() {
                n.findings.push(map_finding(
                    "nobody_connected",
                    "low",
                    "Nobody has connected yet",
                    "Each person's tools fail until they connect their own account.",
                    if mode == "per_user_oauth" {
                        "Each person connects once, under the gear → Profile → My access tokens → Connect."
                    } else {
                        "Each person adds their token once, under the gear → Profile → My access tokens."
                    },
                    Some(PROFILE_TAB),
                ));
            }
        }
        let count = tools_by_conn.get(&name).map_or(0, Vec::len);
        fact(&mut n, "Tools", count.to_string());
        map.add(n);
        map.link(WORKSPACE, &id, mode);
    }

    // A connection the tools name but nobody set up. The default one is what
    // every tool without a connection uses; with no row it sends nothing.
    for (name, tools) in &tools_by_conn {
        let id = conn_id(name);
        if map.has(&id) {
            continue;
        }
        let mut n = node(&id, "connections", "connection", name, "not set up");
        fact(&mut n, "Access", mode_label("none"));
        fact(&mut n, "Tools", tools.len().to_string());
        if name != "default" {
            let mut f = map_finding(
                "connection_missing",
                "high",
                "These tools name a connection that does not exist",
                format!("{} use the connection '{}', which is not set up.", plural(tools.len(), "tool", "tools"), name),
                "Create the connection in Security → Connections, or move these tools to an existing one.",
                Some(CONNECTIONS_TAB),
            );
            f.items = tools.iter().map(|t| t.name.clone()).collect();
            n.findings.push(f);
        }
        map.add(n);
        map.link(WORKSPACE, &id, "none");
    }

    // ── Applications ────────────────────────────────────────────────────────
    let mut by_host: BTreeMap<String, Vec<&ToolRow>> = BTreeMap::new();
    for t in &m.tools {
        by_host.entry(tool_host(t)).or_default().push(t);
    }
    for (host, tools) in &by_host {
        let id = app_id(host);
        let writes = tools.iter().filter(|t| is_write(t)).count();
        let subtitle = if writes > 0 {
            format!("{}, {} can change data", plural(tools.len(), "tool", "tools"), writes)
        } else {
            plural(tools.len(), "tool", "tools")
        };
        let mut n = node(&id, "applications", "application", host, subtitle);
        let first_party = is_first_party(host, &m.own_hosts);
        fact(&mut n, "Owner", if first_party { "api0 or your own network" } else { "Outside api0" });
        let https = tools.iter().all(|t| t.url.trim().to_lowercase().starts_with("https://"));
        fact(&mut n, "HTTPS", if https { "yes" } else { "no" });
        let forwarding = tools.iter().filter(|t| t.forward).count();
        if forwarding > 0 && !first_party {
            fact(&mut n, "Caller's email sent", plural(forwarding, "tool", "tools"));
        }
        fact(&mut n, "Tools", listed(tools.iter().map(|t| t.name.clone())));
        map.add(n);

        let mut per_conn: BTreeMap<String, usize> = BTreeMap::new();
        for t in tools {
            *per_conn.entry(tool_connection(t)).or_default() += 1;
        }
        for (conn, count) in per_conn {
            map.link(&conn_id(&conn), &id, plural(count, "tool", "tools"));
        }
    }

    attach_checks(&mut map, m, checks);

    for n in &mut map.nodes {
        n.status = status_of(&n.findings);
    }
    map
}

fn is_write(t: &ToolRow) -> bool {
    !matches!(t.verb.as_deref().map(str::to_uppercase).as_deref(), Some("GET" | "HEAD"))
}

fn status_of(findings: &[Finding]) -> &'static str {
    let action = |sev: &str| findings.iter().any(|f| f.status == "action" && f.severity.as_deref() == Some(sev));
    if action("high") {
        "blocking"
    } else if findings.iter().any(|f| f.status == "action") {
        "review"
    } else {
        "ok"
    }
}

// ── Audit checks on the nodes they are about ──────────────────────────────────

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

fn audit_finding(check: &Value) -> Finding {
    Finding {
        source: "audit",
        id: s(check, "id"),
        status: s(check, "status"),
        severity: check["severity"].as_str().map(str::to_string),
        title: s(check, "title"),
        detail: s(check, "detail"),
        action: check["action"].as_str().map(str::to_string),
        items: check["items"]
            .as_array()
            .map(|a| a.iter().filter_map(|i| i.as_str().map(str::to_string)).collect())
            .unwrap_or_default(),
        link: check["link"].as_str().map(str::to_string),
    }
}

/// The application nodes whose tools or host an item names, as the audit
/// writes them: `tool`, or `tool (host)`.
fn apps_named(m: &MapFacts, items: &[String]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for item in items {
        let tool_name = item.split(" (").next().unwrap_or(item).trim();
        for t in &m.tools {
            let host = tool_host(t);
            if t.name == tool_name || item.contains(&format!("({host})")) || item == &host {
                out.insert(app_id(&host));
            }
        }
    }
    out
}

fn attach_checks(map: &mut Map, m: &MapFacts, checks: &[Value]) {
    let conn_names: BTreeSet<String> = m.connections.iter().map(|c| c.name.to_lowercase()).collect();
    let channel_ids: Vec<String> = m.channels.iter().map(|c| format!("caller:{}", c.channel)).collect();

    for check in checks {
        let status = s(check, "status");
        if status != "action" && status != "info" {
            continue;
        }
        let f = audit_finding(check);
        let mut targets: BTreeSet<String> = BTreeSet::new();
        match f.id.as_str() {
            // Not about any one part of the setup.
            "retention" => continue,
            "sign_in" => {
                targets.insert(WORKSPACE.into());
                targets.insert(MCP.into());
            }
            "per_person" | "microsoft_directory" => {
                for item in &f.items {
                    let name = item.to_lowercase();
                    if conn_names.contains(&name) {
                        targets.insert(conn_id(&name));
                    } else if item == "Workspace sign-in" {
                        targets.insert(WORKSPACE.into());
                    }
                }
                targets.extend(apps_named(m, &f.items));
                if targets.is_empty() {
                    // "No credential at all" names nothing: it is about every
                    // connection the tools go through.
                    for n in map.nodes.iter().filter(|n| n.column == "connections") {
                        targets.insert(n.id.clone());
                    }
                }
            }
            "accounts_match" | "expired_credentials" => {
                for item in &f.items {
                    let email = item.split([':', ' ']).next().unwrap_or_default().to_lowercase();
                    for p in m.people.iter().filter(|p| p.email.to_lowercase() == email) {
                        targets.insert(conn_id(&p.connection));
                    }
                }
            }
            "tools_https" | "secrets_in_urls" | "identity_headers" | "write_tools" | "valid_https" | "refuses_anonymous" => {
                targets.extend(apps_named(m, &f.items));
            }
            "stale_keys" => {
                targets.insert(KEYS.into());
            }
            "ai_region" => {
                targets.extend(channel_ids.iter().cloned());
            }
            _ => {}
        }
        targets.retain(|t| map.has(t));
        if targets.is_empty() {
            targets.insert(WORKSPACE.into());
        }
        for t in targets {
            map.attach(&t, f.clone());
        }
    }
}

// ── Reading the store ─────────────────────────────────────────────────────────

fn filled(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

async fn read(store: &EndpointStore, tenant: &str, tools: Vec<ToolRow>) -> Result<MapFacts, String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    let e = |e: tokio_postgres::Error| e.to_string();

    let t = client
        .query_one(
            "SELECT mcp_client_id, idp_issuer, idp_client_id, idp_client_secret IS NOT NULL,
                    google_client_id, allow_api0_signin, api0_signin_members_only
               FROM tenants WHERE id = $1",
            &[&tenant],
        )
        .await
        .map_err(e)?;

    let members = client
        .query("SELECT email, role FROM tenant_users WHERE tenant_id = $1 ORDER BY role, email", &[&tenant])
        .await
        .map_err(e)?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let links = client
        .query("SELECT channel, user_email FROM channel_identities WHERE tenant_id = $1 ORDER BY 1, 2", &[&tenant])
        .await
        .map_err(e)?
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    // The keys a person made, not the ones a chat link issues for itself.
    let keys = client
        .query(
            &format!(
                "SELECT key_name, key_prefix, email, to_char(last_used, 'YYYY-MM-DD')
                   FROM api_keys
                  WHERE {REACHES_TENANT} AND is_active
                    AND (expires_at IS NULL OR expires_at > NOW())
                    AND id NOT IN (SELECT api_key_id FROM channel_identities WHERE tenant_id = $1)
                  ORDER BY key_name"
            ),
            &[&tenant],
        )
        .await
        .map_err(e)?
        .iter()
        .map(|r| Key { name: r.get(0), prefix: r.get(1), owner: r.get(2), last_used: r.get(3) })
        .collect();

    let channels = client
        .query(
            "SELECT channel, channel_ref, display_ref, label FROM messaging_channels WHERE tenant_id = $1
             UNION ALL
             SELECT 'whatsapp', phone_number_id, '', label FROM whatsapp_channels WHERE tenant_id = $1
             ORDER BY 1",
            &[&tenant],
        )
        .await
        .map_err(e)?
        .iter()
        .map(|r| Channel { channel: r.get(0), reference: r.get(1), display: r.get(2), label: r.get(3) })
        .collect();

    let connections = client
        .query(
            "SELECT connection_name, auth_mode, oauth_token_url, oauth_authorize_url, oauth_client_id,
                    oauth_client_secret_enc IS NOT NULL, oauth_scope, per_user_scheme,
                    (bearer_token IS NOT NULL OR bearer_token_enc IS NOT NULL
                     OR custom_headers IS NOT NULL OR custom_headers_enc IS NOT NULL),
                    (service_account_json IS NOT NULL OR service_account_json_enc IS NOT NULL)
               FROM tenant_downstream_auth WHERE tenant_id = $1
              ORDER BY connection_name <> 'default', connection_name",
            &[&tenant],
        )
        .await
        .map_err(e)?
        .iter()
        .map(|r| Conn {
            name: r.get(0),
            mode: r.get(1),
            token_url: filled(r.get(2)),
            authorize_url: filled(r.get(3)),
            client_id: filled(r.get(4)),
            has_secret: r.get(5),
            scope: filled(r.get(6)),
            scheme: filled(r.get(7)),
            has_shared_token: r.get(8),
            has_sa_key: r.get(9),
        })
        .collect();

    // A person's own token, or their OAuth refresh row (whose access row may
    // carry the account name). Kinds carry the connection after an '@'.
    let people = client
        .query(
            "SELECT r.user_email, split_part(r.kind, '@', 2),
                    COALESCE(a.verified_identity, r.verified_identity)
               FROM user_downstream_credentials r
               LEFT JOIN user_downstream_credentials a
                 ON a.tenant_id = r.tenant_id AND a.user_email = r.user_email
                AND a.kind = replace(r.kind, 'oauth_refresh', 'oauth_access')
              WHERE r.tenant_id = $1 AND split_part(r.kind, '@', 1) IN ('pat', 'oauth_refresh')
              ORDER BY 1",
            &[&tenant],
        )
        .await
        .map_err(e)?
        .iter()
        .map(|r| {
            let conn: String = r.get(1);
            PersonCred {
                email: r.get(0),
                connection: if conn.trim().is_empty() { "default".into() } else { conn.to_lowercase() },
                account: filled(r.get(2)),
            }
        })
        .collect();

    Ok(MapFacts {
        connector_id: filled(t.get(0)),
        idp_issuer: filled(t.get(1)),
        idp_client_id: filled(t.get(2)),
        idp_secret: t.get(3),
        google_client_id: filled(t.get(4)),
        allow_api0: t.get(5),
        api0_members_only: t.get(6),
        members,
        links,
        keys,
        channels,
        connections,
        people,
        tools,
        own_hosts: first_party_hosts(),
    })
}

/// The probe checks of the last saved audit, and when it ran.
async fn last_probes(store: &EndpointStore, tenant: &str) -> (Vec<Value>, Option<String>) {
    let Ok(client) = store.get_admin_conn().await else { return (vec![], None) };
    let Ok(Some(row)) =
        client.query_opt("SELECT report FROM tenant_security_audits WHERE tenant_id = $1", &[&tenant]).await
    else {
        return (vec![], None);
    };
    let report: Value = row.get(0);
    let checks = report["checks"]
        .as_array()
        .map(|a| a.iter().filter(|c| PROBE_CHECKS.contains(&c["id"].as_str().unwrap_or_default())).cloned().collect())
        .unwrap_or_default();
    (checks, report["generated_at"].as_str().map(str::to_string))
}

/// GET /api/user/security-map?email=…
pub async fn security_map_handler(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    query: web::Query<AuditQuery>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let tenant = match get_default_tenant(&store, &query.email).await {
        Ok(t) => t,
        Err(e) => return failed("find the tenant", e.to_string()),
    };
    if let Some(deny) = refuse_non_editor(&store, &tenant.id, &query.email).await {
        return deny;
    }
    let facts = match collect(&store, &tenant.id).await {
        Ok(f) => f,
        Err(e) => return failed("read the workspace", e),
    };
    let mut checks: Vec<Value> = evaluate(&facts).iter().filter_map(|c| serde_json::to_value(c).ok()).collect();
    let (probes, audit_generated_at) = last_probes(&store, &tenant.id).await;
    checks.extend(probes);

    let map_facts = match read(&store, &tenant.id, facts.tools).await {
        Ok(m) => m,
        Err(e) => return failed("read the workspace's setup", e),
    };
    let map = build(&map_facts, &checks);
    app_log!(info, tenant_id = %tenant.id, email = %query.email, nodes = map.nodes.len(), "Security map read");
    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "tenant_id": tenant.id,
        "tenant_name": tenant.name,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "audit_generated_at": audit_generated_at,
        "nodes": map.nodes,
        "edges": map.edges,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DIR: &str = "27d7b07b-0000-4000-8000-000000000001";
    const APP: &str = "c481c32b-0000-4000-8000-000000000002";

    fn tool(name: &str, url: &str, conn: Option<&str>, verb: &str) -> ToolRow {
        ToolRow {
            name: name.into(),
            url: url.into(),
            forward: false,
            verb: Some(verb.into()),
            has_static_headers: false,
            connection: conn.map(str::to_string),
        }
    }

    fn oauth_conn(name: &str) -> Conn {
        Conn {
            name: name.into(),
            mode: "per_user_oauth".into(),
            token_url: Some(format!("https://login.microsoftonline.com/{DIR}/oauth2/v2.0/token")),
            authorize_url: Some(format!("https://login.microsoftonline.com/{DIR}/oauth2/v2.0/authorize")),
            client_id: Some(APP.into()),
            has_secret: true,
            scope: Some("499b84ac-1321-427f-aa17-267ca6975798/.default offline_access".into()),
            scheme: None,
            has_shared_token: false,
            has_sa_key: false,
        }
    }

    /// An Entra workspace with one per-person connection and a Teams bot, all
    /// in order.
    fn clean() -> MapFacts {
        MapFacts {
            connector_id: Some("acme-tenant-connector".into()),
            idp_issuer: Some(format!("https://login.microsoftonline.com/{DIR}/v2.0")),
            idp_client_id: Some(APP.into()),
            idp_secret: true,
            google_client_id: None,
            allow_api0: false,
            api0_members_only: true,
            members: vec![("ada@example.com".into(), "owner".into()), ("bob@example.com".into(), "member".into())],
            links: vec![("teams".into(), "ada@example.com".into())],
            keys: vec![Key { name: "ci".into(), prefix: "sk_live_ab".into(), owner: "ada@example.com".into(), last_used: None }],
            channels: vec![Channel { channel: "teams".into(), reference: "9f3a1234-aaaa".into(), display: "Acme bot".into(), label: String::new() }],
            connections: vec![oauth_conn("default")],
            people: vec![PersonCred { email: "ada@example.com".into(), connection: "default".into(), account: Some("ada@example.com".into()) }],
            tools: vec![tool("list_items", "https://dev.azure.com/acme/_apis/wit", None, "GET")],
            own_hosts: vec!["api0.ai".into()],
        }
    }

    fn find<'a>(m: &'a Map, id: &str) -> &'a Node {
        m.nodes.iter().find(|n| n.id == id).unwrap_or_else(|| panic!("no node {id}"))
    }

    fn ids(n: &Node) -> Vec<&str> {
        n.findings.iter().map(|f| f.id.as_str()).collect()
    }

    fn value_of<'a>(n: &'a Node, label: &str) -> &'a str {
        n.facts.iter().find(|f| f.label == label).map(|f| f.value.as_str()).unwrap_or_default()
    }

    #[test]
    fn a_clean_setup_is_all_green_and_connected_end_to_end() {
        let m = build(&clean(), &[]);
        assert!(m.nodes.iter().all(|n| n.status == "ok"), "{:#?}", m.nodes);
        for (from, to) in [
            ("caller:mcp", "workspace"),
            ("caller:teams", "workspace"),
            ("caller:keys", "workspace"),
            ("workspace", "conn:default"),
            ("conn:default", "app:dev.azure.com"),
        ] {
            assert!(m.edges.iter().any(|e| e.from == from && e.to == to), "missing {from} → {to}");
        }
    }

    #[test]
    fn nothing_secret_or_whole_leaves() {
        let m = build(&clean(), &[]);
        let text = serde_json::to_string(&m).unwrap();
        assert!(!text.contains(DIR), "directory id leaked");
        assert!(!text.contains(APP), "client id leaked");
        assert!(!text.contains("acme-tenant-connector"));
        assert!(value_of(find(&m, "caller:keys"), "ci").starts_with("sk_live_ab… · ada@example.com"));
        assert_eq!(value_of(find(&m, "workspace"), "Directory"), "27d7…");
        assert_eq!(value_of(find(&m, "conn:default"), "Client secret"), "saved");
    }

    #[test]
    fn short_ids_hide_everything_but_their_start() {
        assert_eq!(short("abcdefgh"), "abcd…");
        assert_eq!(short("abc"), "…");
        assert_eq!(short("  "), "");
    }

    #[test]
    fn a_connection_missing_its_secret_blocks() {
        let mut f = clean();
        f.connections[0].has_secret = false;
        let m = build(&f, &[]);
        let c = find(&m, "conn:default");
        assert_eq!(c.status, "blocking");
        assert!(ids(c).contains(&"connection_incomplete"));
        assert!(c.findings[0].detail.contains("client secret"));
    }

    #[test]
    fn a_secret_in_the_client_id_is_caught_without_being_shown() {
        let mut f = clean();
        f.connections[0].client_id = Some("Q~8sKx.secretvalue".into());
        let m = build(&f, &[]);
        let c = find(&m, "conn:default");
        assert!(ids(c).contains(&"client_id_not_guid"));
        assert!(!serde_json::to_string(&m).unwrap().contains("secretvalue"));
    }

    #[test]
    fn a_tool_on_a_connection_nobody_set_up_gets_a_blocking_node() {
        let mut f = clean();
        f.tools.push(tool("read_mail", "https://graph.microsoft.com/v1.0/me", Some("graph"), "GET"));
        let m = build(&f, &[]);
        let c = find(&m, "conn:graph");
        assert_eq!(c.subtitle, "not set up");
        assert_eq!(c.status, "blocking");
        assert!(m.edges.iter().any(|e| e.from == "conn:graph" && e.to == "app:graph.microsoft.com"));
    }

    #[test]
    fn people_and_the_account_they_act_as_are_listed() {
        let mut f = clean();
        f.people[0].account = Some("ada.lovelace@corp.example".into());
        let m = build(&f, &[]);
        let c = find(&m, "conn:default");
        assert_eq!(value_of(c, "People connected"), "1 of 2 members");
        assert_eq!(value_of(c, "Connected as"), "ada@example.com → ada.lovelace@corp.example");
    }

    #[test]
    fn nobody_connected_or_linked_is_flagged_for_review() {
        let mut f = clean();
        f.people.clear();
        f.links.clear();
        let m = build(&f, &[]);
        assert_eq!(find(&m, "conn:default").status, "review");
        assert_eq!(find(&m, "caller:teams").status, "review");
    }

    #[test]
    fn no_sign_in_method_blocks_the_workspace() {
        let mut f = clean();
        f.idp_issuer = None;
        f.idp_client_id = None;
        let m = build(&f, &[]);
        let w = find(&m, "workspace");
        assert_eq!(w.status, "blocking");
        assert!(ids(w).contains(&"no_sign_in"));
    }

    #[test]
    fn audit_checks_land_on_the_node_they_are_about() {
        let mut f = clean();
        f.tools.push(tool("delete_item", "http://reports.example.org/items/1", None, "DELETE"));
        let checks = vec![
            json!({"id": "tools_https", "status": "action", "severity": "high", "title": "HTTPS", "detail": "", "items": ["delete_item (reports.example.org)"]}),
            json!({"id": "stale_keys", "status": "action", "severity": "low", "title": "Keys", "detail": "", "items": ["ci (sk_live_ab…)"]}),
            json!({"id": "ai_region", "status": "action", "severity": "medium", "title": "Region", "detail": "", "items": []}),
            json!({"id": "editors", "status": "action", "severity": "low", "title": "Editors", "detail": "", "items": []}),
            json!({"id": "encrypted", "status": "pass", "title": "Encrypted", "detail": "", "items": []}),
            json!({"id": "retention", "status": "info", "title": "Retention", "detail": "", "items": []}),
        ];
        let m = build(&f, &checks);
        assert_eq!(ids(find(&m, "app:reports.example.org")), vec!["tools_https"]);
        assert_eq!(find(&m, "app:reports.example.org").status, "blocking");
        assert_eq!(ids(find(&m, "caller:keys")), vec!["stale_keys"]);
        assert_eq!(ids(find(&m, "caller:teams")), vec!["ai_region"]);
        assert_eq!(ids(find(&m, "workspace")), vec!["editors"]);
        assert!(m.nodes.iter().all(|n| !ids(n).contains(&"encrypted") && !ids(n).contains(&"retention")));
    }

    #[test]
    fn a_shared_credential_check_lands_on_the_named_connection() {
        let mut f = clean();
        f.connections.push(Conn { mode: "static_bearer".into(), has_shared_token: true, ..oauth_conn("reports") });
        let checks = vec![json!({"id": "per_person", "status": "action", "severity": "medium", "title": "Per person", "detail": "", "items": ["reports"]})];
        let m = build(&f, &checks);
        assert_eq!(ids(find(&m, "conn:reports")), vec!["per_person"]);
        assert!(ids(find(&m, "conn:default")).is_empty());
    }
}
