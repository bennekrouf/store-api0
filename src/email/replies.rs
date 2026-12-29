// src/email/replies.rs
//
// Who has written back, read over IMAP from the mailbox replies go to
// (MAYORANA_REPLY_TO). Read-only: the folder is opened with EXAMINE and only
// searched, so nothing is fetched, moved or marked as read.
//
//   REPLIES_IMAP_HOST       e.g. imap.gmail.com, on port 993
//   REPLIES_IMAP_USER       the mailbox MAYORANA_REPLY_TO delivers to
//   REPLIES_IMAP_PASSWORD   an app password, where the provider has them
//
// A reply counts by its sender. Someone answering from another address of
// theirs is not recognised.

use anyhow::{anyhow, bail, Context};
use async_imap::types::NameAttribute;
use chrono::{DateTime, Duration, Utc};
use futures::TryStreamExt;
use std::collections::HashSet;

const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

fn setting(name: &str) -> anyhow::Result<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty()).ok_or_else(|| anyhow!("{name} is not set"))
}

/// The search for mail from `email` since the day before `since` (servers
/// compare dates in their own time zone). None for an address that cannot be
/// quoted safely in a command.
fn search_for(email: &str, since: DateTime<Utc>) -> Option<String> {
    let safe = email.contains('@') && email.chars().all(|c| c.is_ascii_graphic() && c != '"' && c != '\\');
    safe.then(|| format!("FROM \"{email}\" SINCE {}", (since - Duration::days(1)).format("%d-%b-%Y")))
}

/// Of `people` (address, when first written to), those who have written since.
/// An error means not knowing, never "nobody did".
pub async fn who_replied(people: &[(String, DateTime<Utc>)]) -> anyhow::Result<HashSet<String>> {
    if super::founder_reply_to().is_none() {
        bail!("MAYORANA_REPLY_TO is not set, so replies do not reach the mailbox read here");
    }
    let (host, user, password) =
        (setting("REPLIES_IMAP_HOST")?, setting("REPLIES_IMAP_USER")?, setting("REPLIES_IMAP_PASSWORD")?);
    tokio::time::timeout(TIMEOUT, search(&host, &user, &password, people)).await.context("the mailbox took too long")?
}

async fn search(host: &str, user: &str, password: &str, people: &[(String, DateTime<Utc>)]) -> anyhow::Result<HashSet<String>> {
    let tcp = tokio::net::TcpStream::connect((host, 993)).await.context("connecting")?;
    let tls = tokio_native_tls::TlsConnector::from(native_tls::TlsConnector::new()?);
    let mut client = async_imap::Client::new(tls.connect(host, tcp).await.context("TLS")?);
    client.read_response().await?.ok_or_else(|| anyhow!("no greeting"))?;
    let mut session = client.login(user, password).await.map_err(|(e, _)| anyhow!("signing in: {e}"))?;

    // Everything received, where the server has such a folder (Gmail): a reply
    // may already be archived. Its name depends on the account's language.
    let folders: Vec<_> = session.list(Some(""), Some("*")).await?.try_collect().await?;
    let folder = folders
        .iter()
        .find(|f| f.attributes().iter().any(|a| matches!(a, NameAttribute::All)))
        .map_or("INBOX", |f| f.name())
        .to_string();
    session.examine(&folder).await.with_context(|| format!("opening {folder}"))?;

    let mut replied = HashSet::new();
    for (email, since) in people {
        // Not searchable: treated as a reply, which ends the emails.
        let found = match search_for(email, *since) {
            Some(query) => !session.uid_search(&query).await?.is_empty(),
            None => true,
        };
        if found {
            replied.insert(email.clone());
        }
    }
    let _ = session.logout().await;
    Ok(replied)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn a_search_names_the_sender_and_starts_a_day_early() {
        let since = Utc.with_ymd_and_hms(2027, 1, 1, 9, 0, 0).unwrap();
        assert_eq!(search_for("jo@example.com", since).as_deref(), Some("FROM \"jo@example.com\" SINCE 31-Dec-2026"));
    }

    #[test]
    fn an_address_cannot_break_out_of_the_command() {
        let now = Utc::now();
        for bad in ["a\"@example.com", "a\\@example.com", "a@example.com\r\nX", "a b@example.com", "é@example.com", "nobody"] {
            assert!(search_for(bad, now).is_none(), "{bad:?}");
        }
    }
}
