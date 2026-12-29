// src/email/follow_up.rs
//
// The four emails someone gets after downloading an app for the first time:
// what do you think of it, a free month of Pro, a hand with it, and a last
// one. Sent daily with the other engagement emails, in place of exporting the
// people and writing to each by hand.
//
// Who gets them: someone first seen after this was turned on, who ticked the
// box asking for product emails and downloaded one of the apps in
// APP_FOLLOW_UPS. That variable is also the switch: unset, nothing is sent.
//
//   APP_FOLLOW_UPS="some-app=Some App,other=Other"   (id on the site = name)
//
// What ends it early: a reply, an unsubscribe (or no consent any more), a paid
// or granted plan. Replies are looked for in the mailbox they go to
// (super::replies). The second email on all say "I haven't heard back", so
// they wait for as long as that mailbox cannot be read, and a sequence that
// waited more than STALE_DAYS is ended rather than picked up out of the blue.
//
// The site promises at most one email a week, hence no gap under 7 days.

use super::{deliver_internal, replies, EmailKind, Lang};
use crate::app_log;
use crate::endpoint_store::EndpointStore;
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Days to wait before each email: the first counts from when the download was
/// seen, the others from the email before.
const GAPS: [i32; 4] = [3, 7, 8, 7];
const LAST_STEP: i16 = GAPS.len() as i16;
const STALE_DAYS: i32 = 30;

/// When this was first turned on, in system_config: people known before then
/// were written to by hand and are left out.
const SINCE_KEY: &str = "app_follow_ups.since";

/// The apps to follow up on, by their id on the site. An entry whose id could
/// not be part of a link is dropped.
fn parse_apps(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|entry| entry.split_once('='))
        .map(|(id, name)| (id.trim().to_string(), name.trim().to_string()))
        .filter(|(id, name)| {
            !id.is_empty() && !name.is_empty() && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
        .collect()
}

/// The app to write about: of those followed up on, the one downloaded last.
/// `downloads` is the site's record, { <app>: { last_at, … } }; its dates are
/// ISO 8601 in UTC, which sort as text.
fn pick_app(downloads: &serde_json::Value, apps: &HashMap<String, String>) -> Option<String> {
    downloads
        .as_object()?
        .iter()
        .filter(|(id, _)| apps.contains_key(*id))
        .max_by_key(|(_, d)| d.get("last_at").and_then(|v| v.as_str()).unwrap_or("").to_string())
        .map(|(id, _)| id.clone())
}

/// The moment this was first turned on, set now if it never was.
async fn turned_on_at(store: &EndpointStore) -> Result<DateTime<Utc>, String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    client
        .execute(
            "INSERT INTO system_config (key, value, updated_at) VALUES ($1, $2, NOW()) ON CONFLICT (key) DO NOTHING",
            &[&SINCE_KEY, &Utc::now().to_rfc3339()],
        )
        .await
        .map_err(|e| e.to_string())?;
    let row = client
        .query_one("SELECT value FROM system_config WHERE key = $1", &[&SINCE_KEY])
        .await
        .map_err(|e| e.to_string())?;
    DateTime::parse_from_rfc3339(row.get(0)).map(|d| d.with_timezone(&Utc)).map_err(|e| format!("{SINCE_KEY}: {e}"))
}

/// Starts a sequence for everyone new who is entitled to one. Once per person,
/// whatever they download later.
async fn enrol(store: &EndpointStore, apps: &HashMap<String, String>, since: DateTime<Utc>) -> Result<(), String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    let rows = client
        .query(
            "SELECT i.email, i.locale, a.prefs->'downloads'
               FROM email_opt_ins i
               JOIN person_sources ps ON ps.email = i.email
               JOIN app_user_prefs a ON lower(a.email) = i.email
              WHERE i.brand = 'mayorana'
                AND ps.created_at >= $1
                AND jsonb_typeof(a.prefs->'downloads') = 'object'
                AND NOT EXISTS (SELECT 1 FROM app_follow_ups f WHERE f.email = i.email)",
            &[&since],
        )
        .await
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (email, locale): (String, Option<String>) = (row.get(0), row.get(1));
        let Some(app) = pick_app(&row.get(2), apps) else { continue };
        let lang = Lang::from_tag(locale.as_deref()).tag();
        client
            .execute(
                "INSERT INTO app_follow_ups (email, app, locale) VALUES ($1, $2, $3) ON CONFLICT (email) DO NOTHING",
                &[&email, &app, &lang],
            )
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Ends the sequences nobody should get any more of.
async fn stop_ineligible(store: &EndpointStore) -> Result<(), String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    client
        .execute(
            "UPDATE app_follow_ups f SET stopped_at = NOW(), stop_reason = 'plan'
              WHERE f.stopped_at IS NULL
                AND EXISTS (SELECT 1 FROM subscriptions s
                             WHERE s.email = f.email AND NOT s.is_free
                               AND s.status IN ('active', 'trialing') AND s.period_end > NOW())",
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
    client
        .execute(
            "UPDATE app_follow_ups f SET stopped_at = NOW(), stop_reason = 'no_consent'
              WHERE f.stopped_at IS NULL
                AND (NOT EXISTS (SELECT 1 FROM email_opt_ins i WHERE i.email = f.email AND i.brand = 'mayorana')
                     OR EXISTS (SELECT 1 FROM email_opt_outs o WHERE o.email = f.email AND o.brand = 'mayorana'))",
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
    client
        .execute(
            "UPDATE app_follow_ups SET stopped_at = NOW(), stop_reason = 'stale'
              WHERE stopped_at IS NULL AND COALESCE(last_sent_at, started_at) < NOW() - make_interval(days => $1)",
            &[&STALE_DAYS],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Someone whose next email is due.
#[derive(Debug, Clone)]
struct Due {
    email: String,
    app: String,
    lang: Lang,
    /// How many they have had.
    sent: i16,
    first_sent_at: Option<DateTime<Utc>>,
    last_sent_at: Option<DateTime<Utc>>,
}

/// An hour's grace on each gap: the daily run drifts by seconds, and without it
/// an email could slip a whole day.
async fn due(store: &EndpointStore) -> Result<Vec<Due>, String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    let rows = client
        .query(
            "SELECT email, app, locale, step, first_sent_at, last_sent_at FROM app_follow_ups
              WHERE stopped_at IS NULL AND step < $2
                AND COALESCE(last_sent_at, started_at)
                    < NOW() - make_interval(days => ($1::int[])[step + 1]) + INTERVAL '1 hour'
              ORDER BY started_at",
            &[&GAPS.to_vec(), &LAST_STEP],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .map(|r| Due {
            email: r.get(0),
            app: r.get(1),
            lang: Lang::from_tag(Some(r.get(2))),
            sent: r.get(3),
            first_sent_at: r.get(4),
            last_sent_at: r.get(5),
        })
        .collect())
}

async fn stop(store: &EndpointStore, email: &str, reason: &str) -> Result<(), String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    client
        .execute(
            "UPDATE app_follow_ups SET stopped_at = NOW(), stop_reason = $2 WHERE email = $1 AND stopped_at IS NULL",
            &[&email, &reason],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Marks the next email as sent, before it is: two runs at once (a restart
/// during a deploy) cannot both send it. False when another run got there.
async fn claim(store: &EndpointStore, person: &Due) -> Result<bool, String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    let n = client
        .execute(
            "UPDATE app_follow_ups
                SET step = step + 1, last_sent_at = NOW(), first_sent_at = COALESCE(first_sent_at, NOW())
              WHERE email = $1 AND step = $2 AND stopped_at IS NULL",
            &[&person.email, &person.sent],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(n == 1)
}

/// Takes a claim back after a failed send, so the next run tries again.
async fn unclaim(store: &EndpointStore, person: &Due) -> Result<(), String> {
    let client = store.get_admin_conn().await.map_err(|e| e.to_string())?;
    client
        .execute(
            "UPDATE app_follow_ups SET step = $2, first_sent_at = $3, last_sent_at = $4
              WHERE email = $1 AND step = $2 + 1",
            &[&person.email, &person.sent, &person.first_sent_at, &person.last_sent_at],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Those still to be written to once the mailbox has been read. `replied` is
/// None when it could not be: then only a first email, which assumes nothing
/// about a reply, may go.
fn may_send(person: &Due, replied: Option<&HashSet<String>>) -> bool {
    match replied {
        Some(replied) => !replied.contains(&person.email),
        None => person.sent == 0,
    }
}

async fn run(store: &Arc<EndpointStore>, apps: &HashMap<String, String>) -> Result<usize, String> {
    let since = turned_on_at(store).await?;
    enrol(store, apps, since).await?;
    stop_ineligible(store).await?;
    let due = due(store).await?;

    let waiting: Vec<(String, DateTime<Utc>)> =
        due.iter().filter_map(|p| p.first_sent_at.map(|at| (p.email.clone(), at))).collect();
    let replied = if waiting.is_empty() {
        Some(HashSet::new())
    } else {
        match replies::who_replied(&waiting).await {
            Ok(replied) => Some(replied),
            Err(e) => {
                app_log!(error, held = waiting.len(), "[scheduler] Replies not read, app follow-ups held: {}", e);
                None
            }
        }
    };
    for email in replied.iter().flatten() {
        stop(store, email, "replied").await?;
    }

    let mut sent = 0;
    for person in due.iter().filter(|p| may_send(p, replied.as_ref())) {
        // An app taken off the list keeps its place, and goes stale.
        let Some(app_name) = apps.get(&person.app) else { continue };
        if !claim(store, person).await? {
            continue;
        }
        let kind = EmailKind::AppFollowUp {
            step: person.sent + 1,
            app_id: person.app.clone(),
            app_name: app_name.clone(),
            lang: person.lang,
        };
        match deliver_internal(store, &person.email, &kind).await {
            Ok(()) => {
                sent += 1;
                if person.sent + 1 == LAST_STEP {
                    stop(store, &person.email, "done").await?;
                }
            }
            Err(e) => {
                app_log!(error, to = %person.email, step = person.sent + 1, "App follow-up failed: {}", e);
                unclaim(store, person).await?;
            }
        }
    }
    Ok(sent)
}

/// Daily, with the other engagement emails.
pub async fn send_due(store: &Arc<EndpointStore>) {
    let apps = parse_apps(&std::env::var("APP_FOLLOW_UPS").unwrap_or_default());
    if apps.is_empty() {
        return;
    }
    match run(store, &apps).await {
        Ok(sent) => app_log!(info, "[scheduler] App follow-ups sent: {}", sent),
        Err(e) => app_log!(error, "[scheduler] App follow-ups stopped: {}", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apps() -> HashMap<String, String> {
        parse_apps("cutter=Cutter, two-words = Two Words ,Bad/Id=Bad,=None,nameless=")
    }

    #[test]
    fn only_usable_entries_are_apps() {
        let apps = apps();
        assert_eq!(apps.len(), 2);
        assert_eq!(apps["two-words"], "Two Words");
        assert!(parse_apps("").is_empty());
    }

    #[test]
    fn the_last_download_we_follow_up_on_is_picked() {
        let downloads = json!({
            "cutter": { "last_at": "2026-12-01T10:00:00.000Z" },
            "two-words": { "last_at": "2026-12-03T10:00:00.000Z" },
            "unlisted": { "last_at": "2026-12-09T10:00:00.000Z" },
        });
        assert_eq!(pick_app(&downloads, &apps()).as_deref(), Some("two-words"));
        assert_eq!(pick_app(&json!({ "unlisted": {} }), &apps()), None);
        assert_eq!(pick_app(&json!({ "cutter": 1 }), &apps()).as_deref(), Some("cutter"), "a malformed record still counts");
        assert_eq!(pick_app(&json!([]), &apps()), None);
    }

    #[test]
    fn never_more_than_one_email_a_week() {
        assert!(GAPS[1..].iter().all(|d| *d >= 7));
    }

    #[test]
    fn a_reply_stops_it_and_an_unread_mailbox_holds_all_but_the_first() {
        let person = |sent: i16| Due {
            email: "a@example.com".into(),
            app: "cutter".into(),
            lang: Lang::En,
            sent,
            first_sent_at: None,
            last_sent_at: None,
        };
        let replied = HashSet::from(["a@example.com".to_string()]);
        assert!(!may_send(&person(1), Some(&replied)));
        assert!(may_send(&person(1), Some(&HashSet::new())));
        assert!(may_send(&person(0), None));
        assert!(!may_send(&person(1), None));
    }
}

/// Against a real database — see tenant_members::db_tests for how to run.
#[cfg(test)]
mod db_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn new_people_who_asked_are_followed_until_something_ends_it() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        let store = EndpointStore::new(&url).await.expect("store");
        let run = uuid::Uuid::new_v4().simple().to_string();
        let who = |name: &str| format!("{name}-{run}@example.com");
        let apps = parse_apps("cutter=Cutter");
        let c = store.get_admin_conn().await.unwrap();
        // name, days since first seen, opted in, app downloaded
        for (name, days, opted_in, app) in [
            ("new", 0, true, "cutter"),
            ("leaves", 0, true, "cutter"),
            ("silent", 0, false, "cutter"),
            ("known", 10, true, "cutter"),
            ("other-app", 0, true, "unlisted"),
        ] {
            c.execute(
                "INSERT INTO person_sources (email, created_at) VALUES ($1, NOW() - make_interval(days => $2))",
                &[&who(name), &days],
            )
            .await
            .unwrap();
            c.execute(
                "INSERT INTO app_user_prefs (app, email, prefs)
                 VALUES ('site', $1, jsonb_build_object('downloads', jsonb_build_object($2::text, '{}'::jsonb)))",
                &[&who(name), &app],
            )
            .await
            .unwrap();
            if opted_in {
                c.execute(
                    "INSERT INTO email_opt_ins (email, brand, source, locale) VALUES ($1, 'mayorana', 'sign-in', 'fr')",
                    &[&who(name)],
                )
                .await
                .unwrap();
            }
        }
        let ours = |due: Vec<Due>| {
            let mut v: Vec<Due> = due.into_iter().filter(|d| d.email.contains(&run)).collect();
            v.sort_by(|a, b| a.email.cmp(&b.email));
            v
        };
        let age = |days: i32| {
            let (c, run) = (&c, &run);
            async move {
                c.execute(
                    "UPDATE app_follow_ups SET started_at = started_at - make_interval(days => $2),
                            last_sent_at = last_sent_at - make_interval(days => $2)
                      WHERE email LIKE '%' || $1 || '%'",
                    &[run, &days],
                )
                .await
                .unwrap();
            }
        };

        enrol(&store, &apps, Utc::now() - chrono::Duration::days(1)).await.unwrap();
        assert!(ours(due(&store).await.unwrap()).is_empty(), "not on the day of the download");
        age(3).await;
        let first = ours(due(&store).await.unwrap());
        assert_eq!(first.iter().map(|d| d.email.clone()).collect::<Vec<_>>(), vec![who("leaves"), who("new")]);
        assert_eq!(first[1].lang, Lang::Fr);

        assert!(claim(&store, &first[1]).await.unwrap());
        assert!(!claim(&store, &first[1]).await.unwrap(), "claimed once");
        unclaim(&store, &first[1]).await.unwrap();
        assert_eq!(ours(due(&store).await.unwrap()).len(), 2, "a failed send is due again");
        for person in &first {
            assert!(claim(&store, person).await.unwrap());
        }
        assert!(ours(due(&store).await.unwrap()).is_empty());

        age(7).await;
        c.execute("INSERT INTO email_opt_outs (email, brand) VALUES ($1, 'mayorana')", &[&who("leaves")]).await.unwrap();
        stop_ineligible(&store).await.unwrap();
        let second = ours(due(&store).await.unwrap());
        assert_eq!(second.len(), 1);
        assert_eq!((second[0].email.clone(), second[0].sent), (who("new"), 1));

        stop(&store, &who("new"), "replied").await.unwrap();
        enrol(&store, &apps, Utc::now() - chrono::Duration::days(1)).await.unwrap();
        age(60).await;
        assert!(ours(due(&store).await.unwrap()).is_empty(), "ended for good");
    }
}
