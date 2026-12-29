// src/admin/user_admin.rs
//
// The super admin's changes to one person in the user directory
// (admin/users_directory.rs).
//
//   POST /api/admin/licences/plan   { subscription_id, plan_id, gift? }
//        Moves a licence to another plan. A Stripe subscription switches price
//        as the customer portal would (prorated: the difference is billed or
//        credited on the next invoice) and is synced back from Stripe; a free
//        or hand-granted licence changes in the database only.
//        gift: true upgrades a Stripe subscription without changing what the
//        customer pays: the dearer plan's price, nothing prorated, and a coupon
//        taking the difference off every invoice for as long as the gift lasts.
//        Any later move without gift ends it (the coupon comes off, nothing
//        prorated, since the month was paid at the gifted price). A gift is
//        announced to the customer by email (EmailKind::PlanGifted).
//        gift: true on a free licence moving to a paid plan marks it a gift
//        (gift_paid_plan_id keeps the free plan) and sends the same email;
//        nothing is billed. Moving it again without gift ends the mark.
//   POST /api/admin/users/delete    { email, confirm_email }
//        Deletes a person: their account, memberships, keys, the workspaces
//        only they belong to, and their licences. Refused while they pay
//        through Stripe (cancel first) or are the only owner of a workspace
//        others use (hand it over first).
//   POST /api/admin/licences/grant  { email, plan_id, months?, credits?, send_email? }
//        Gives a licence by hand, without Stripe (what scripts/grant-licence.sh
//        did) → { licence, subscription_id, period_end }. months: 0 or absent is
//        for good. credits: for the whole period, since a granted licence never
//        refills; by default the plan's monthly credits for each month (120
//        months when for good). plan_id "owner" (every app, never on sale) is
//        made if missing. send_email: the licence is emailed to them.
//   POST /api/admin/licences/topup  { subscription_id, credits }
//        Adds AI credits to a licence granted by hand → { credits_granted, credits_used }.
//   POST /api/admin/licences/remove { subscription_id }
//        Ends a licence granted by hand, now. Its row stays, as an ended one, for
//        the usage history. Not a Stripe one (it would go on being billed) nor a
//        free one, gifts included: an email has one, and it is what refills.
//   POST /api/admin/licences/reveal { subscription_id }
//        The number of a gift or a licence granted by hand → { licence }. Asked for one at a
//        time and logged: it spends the holder's credits, so it stays out of the
//        user directory, which the admin MCP server reads too.
//
// All need X-Internal-Secret; the gateway restricts them to the super admin.

use crate::admin::tenant_overview::cascade_steps;
use crate::app_log;
use crate::email::{send_async, EmailKind, Lang};
use crate::endpoint_store::EndpointStore;
use crate::middleware::internal_secret::require_internal_secret;
use crate::payment::plans;
use crate::payment::service::PaymentService;
use crate::payment::subscription::sync_subscription;
use actix_web::{web, HttpRequest, HttpResponse, Responder};
use serde::Deserialize;
use std::sync::Arc;

fn fail(status: actix_web::http::StatusCode, error: &str) -> HttpResponse {
    HttpResponse::build(status).json(serde_json::json!({ "success": false, "error": error }))
}

fn bad_request(error: &str) -> HttpResponse {
    fail(actix_web::http::StatusCode::BAD_REQUEST, error)
}

fn server_error(error: &str) -> HttpResponse {
    fail(actix_web::http::StatusCode::INTERNAL_SERVER_ERROR, error)
}

#[derive(Debug, Deserialize)]
pub struct ChangePlanBody {
    pub subscription_id: String,
    pub plan_id: String,
    /// Give the plan, keeping what the customer pays (Stripe subscriptions only).
    #[serde(default)]
    pub gift: bool,
}

/// What a gift takes off each invoice so the customer goes on paying for
/// `paid` while on `to`, in cents; an error when `to` is not an upgrade.
fn gift_amount_off(paid: &plans::Plan, to: &plans::Plan) -> Result<i64, String> {
    if !paid.currency.eq_ignore_ascii_case(&to.currency) {
        return Err(format!("{} and {} are in different currencies: a gift needs the same", paid.name, to.name));
    }
    let off = to.price_cents - paid.price_cents;
    if off <= 0 {
        return Err(format!("A gift is an upgrade: pick a plan dearer than {}, which they pay for", paid.name));
    }
    Ok(off)
}

pub async fn change_licence_plan(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    stripe: web::Data<Arc<PaymentService>>,
    body: web::Json<ChangePlanBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => return server_error("Database unavailable"),
    };
    let row = match client
        .query_opt(
            "SELECT email, plan_id, stripe_customer_id, is_free, gift_paid_plan_id, locale FROM subscriptions \
              WHERE id = $1 AND licence IS NOT NULL",
            &[&body.subscription_id],
        )
        .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return fail(actix_web::http::StatusCode::NOT_FOUND, "No such licence"),
        Err(e) => {
            app_log!(error, error = %e, "Licence lookup failed");
            return server_error("Query failed");
        }
    };
    let email: String = row.get(0);
    let from: String = row.get(1);
    let on_stripe = !row.get::<_, String>(2).is_empty();
    let is_free: bool = row.get(3);
    // The plan they pay for while a gift lasts.
    let gifted_from: Option<String> = row.get(4);
    let lang = Lang::from_tag(row.get::<_, Option<String>>(5).as_deref());
    // Set once a gift is given: the plan they go on paying for, for the email.
    let mut gift_paid_name: Option<String> = None;
    if from == body.plan_id {
        return bad_request("The licence is already on that plan");
    }
    if body.gift && !on_stripe && !is_free {
        return bad_request("Only a paid subscription or a free licence can be a gift: a granted one is set by hand");
    }
    let plan = match plans::get_plan(&store, &body.plan_id).await {
        Ok(Some(p)) => p,
        Ok(None) => return bad_request("No such plan"),
        Err(e) => {
            app_log!(error, error = %e, "Plan lookup failed");
            return server_error("Query failed");
        }
    };

    if on_stripe {
        if plan.is_free() {
            return bad_request("A paid subscription can't move to a free plan: cancel it instead");
        }
        let Some(price) = plan.stripe_price_id.as_deref() else {
            return bad_request("That plan has no Stripe price yet: put it on sale in Plans first");
        };
        let id = body.subscription_id.as_str();
        let changed = if body.gift {
            let paid_id = gifted_from.clone().unwrap_or_else(|| from.clone());
            let paid = match plans::get_plan(&store, &paid_id).await {
                Ok(Some(p)) => p,
                Ok(None) => return server_error("The plan they pay for no longer exists"),
                Err(e) => {
                    app_log!(error, error = %e, "Plan lookup failed");
                    return server_error("Query failed");
                }
            };
            let off = match gift_amount_off(&paid, &plan) {
                Ok(off) => off,
                Err(why) => return bad_request(&why),
            };
            let gifted = match stripe.gift_coupon(off, &plan.currency).await {
                Ok(coupon) => stripe.switch_subscription_price(id, price, Some(&coupon)).await,
                Err(e) => Err(e),
            };
            if gifted.is_ok() {
                gift_paid_name = Some(paid.name.clone());
                if let Err(e) = client
                    .execute("UPDATE subscriptions SET gift_paid_plan_id = $2 WHERE id = $1", &[&id, &paid.id])
                    .await
                {
                    app_log!(error, error = %e, subscription_id = %id, "Marking the gift failed");
                }
            }
            gifted
        } else if gifted_from.is_some() {
            // Ending a gift: this month was paid at the gifted price, so
            // nothing is prorated, and the next invoice is the new plan's.
            match stripe.switch_subscription_price(id, price, None).await {
                Ok(_) => match stripe.remove_subscription_discount(id).await {
                    Ok(()) => stripe.retrieve_subscription(id).await,
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            }
        } else {
            stripe.change_subscription_price(id, price).await
        };
        let sub = match changed {
            Ok(s) => s,
            Err(e) => {
                app_log!(error, error = %e, subscription_id = %id, gift = body.gift, "Stripe plan change failed");
                return server_error(&format!("Stripe refused the change: {}", e));
            }
        };
        // The webhook will say the same; syncing now shows the change at once.
        if let Err(e) = sync_subscription(store.get_ref(), &sub).await {
            app_log!(error, error = %e, subscription_id = %body.subscription_id, "Sync after plan change failed");
            return server_error("Changed in Stripe, but the sync failed: the webhook will catch up");
        }
        if let Some(paid_plan_name) = gift_paid_name {
            send_async(
                Arc::clone(store.get_ref()),
                email.clone(),
                EmailKind::PlanGifted {
                    plan_name: plan.name.clone(),
                    paid_plan_name,
                    pays_nothing: false,
                    apps: if plans::includes(&plan.products, "*") { "*".into() } else { plan.products.join(", ") },
                    monthly_credits: plan.monthly_credits,
                    lang,
                },
            );
        }
    } else {
        if body.gift && plan.is_free() {
            return bad_request("A gift is an upgrade: pick a paid plan");
        }
        // A gifted free licence remembers the plan it came from; any move
        // without gift ends that.
        let gift_from: Option<String> = if body.gift { Some(gifted_from.clone().unwrap_or_else(|| from.clone())) } else { None };
        // A free licence starts every month with its plan's credits, so it
        // takes the new plan's now. A granted one's credits are a total set by
        // hand for its whole period (scripts/grant-licence.sh): they stay.
        if let Err(e) = client
            .execute(
                "UPDATE subscriptions SET plan_id = $2, \
                        credits_granted = CASE WHEN is_free THEN $3 ELSE credits_granted END, \
                        gift_paid_plan_id = $4, \
                        updated_at = NOW() \
                  WHERE id = $1",
                &[&body.subscription_id, &plan.id, &plan.monthly_credits, &gift_from],
            )
            .await
        {
            app_log!(error, error = %e, "Licence plan update failed");
            return server_error("Update failed");
        }
        if body.gift {
            let from_name = match plans::get_plan(&store, &from).await {
                Ok(Some(p)) => p.name,
                _ => from.clone(),
            };
            send_async(
                Arc::clone(store.get_ref()),
                email.clone(),
                EmailKind::PlanGifted {
                    plan_name: plan.name.clone(),
                    paid_plan_name: from_name,
                    pays_nothing: true,
                    apps: if plans::includes(&plan.products, "*") { "*".into() } else { plan.products.join(", ") },
                    monthly_credits: plan.monthly_credits,
                    lang,
                },
            );
        }
    }

    app_log!(warn, subscription_id = %body.subscription_id, email = %email, from = %from, to = %plan.id,
        on_stripe, is_free, gift = body.gift, gift_ended = gifted_from.is_some() && !body.gift,
        "Licence plan changed by an administrator");
    HttpResponse::Ok().json(serde_json::json!({
        "success": true, "plan_id": plan.id, "on_stripe": on_stripe, "gift": body.gift,
    }))
}

#[derive(Debug, Deserialize)]
pub struct DeleteUserBody {
    pub email: String,
    /// The email retyped: a person is not deleted by a stray click.
    pub confirm_email: String,
}

/// What goes with a person, in order, each taking their lower-cased email as
/// `$1`. Their keys' usage logs first, since the logs hold a foreign key to
/// the keys. Kept: llm_usage, credit_transactions and the other usage logs
/// (financial history), and email_opt_outs (an unsubscribe must outlive them).
const PERSON_STEPS: &[(&str, &str)] = &[
    ("api_usage_logs", "DELETE FROM api_usage_logs WHERE key_id IN (SELECT id FROM api_keys WHERE lower(email) = $1)"),
    ("api_keys", "DELETE FROM api_keys WHERE lower(email) = $1"),
    ("user_endpoints", "DELETE FROM user_endpoints WHERE lower(email) = $1"),
    ("user_groups", "DELETE FROM user_groups WHERE lower(email) = $1"),
    ("tenant_users", "DELETE FROM tenant_users WHERE lower(email) = $1"),
    ("tenant_invites", "DELETE FROM tenant_invites WHERE lower(email) = $1"),
    ("domains", "DELETE FROM domains WHERE lower(email) = $1"),
    ("reference_data", "DELETE FROM reference_data WHERE lower(email) = $1"),
    ("user_roles", "DELETE FROM user_roles WHERE lower(email) = $1"),
    ("app_user_prefs", "DELETE FROM app_user_prefs WHERE lower(email) = $1"),
    ("user_downstream_credentials", "DELETE FROM user_downstream_credentials WHERE lower(user_email) = $1"),
    ("downstream_oauth_requests", "DELETE FROM downstream_oauth_requests WHERE lower(user_email) = $1"),
    ("channel_link_codes", "DELETE FROM channel_link_codes WHERE lower(user_email) = $1"),
    ("channel_identities", "DELETE FROM channel_identities WHERE lower(user_email) = $1"),
    ("email_opt_ins", "DELETE FROM email_opt_ins WHERE lower(email) = $1"),
    ("app_follow_ups", "DELETE FROM app_follow_ups WHERE email = $1"),
    ("subscriptions", "DELETE FROM subscriptions WHERE email = $1"),
    ("user_preferences", "DELETE FROM user_preferences WHERE lower(email) = $1"),
    ("person_sources", "DELETE FROM person_sources WHERE email = $1"),
];

pub async fn delete_user(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<DeleteUserBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let email = body.email.trim().to_lowercase();
    if email.is_empty() || body.confirm_email.trim().to_lowercase() != email {
        return bad_request("Confirmation does not match the email");
    }
    let mut client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => return server_error("Database unavailable"),
    };
    let tx = match client.transaction().await {
        Ok(t) => t,
        Err(_) => return server_error("Database unavailable"),
    };

    // Stripe would go on billing a subscription whose row is gone.
    match tx
        .query_opt(
            "SELECT 1 FROM subscriptions WHERE email = $1 AND stripe_customer_id <> '' \
                AND status NOT IN ('canceled', 'incomplete_expired', 'upgraded')",
            &[&email],
        )
        .await
    {
        Ok(Some(_)) => return bad_request("They have a Stripe subscription: cancel it first, then delete them"),
        Ok(None) => {}
        Err(e) => {
            app_log!(error, error = %e, "Delete user: subscription check failed");
            return server_error("Query failed");
        }
    }
    match tx
        .query_opt("SELECT 1 FROM user_roles WHERE lower(email) = $1 AND role = 'super_admin'", &[&email])
        .await
    {
        Ok(Some(_)) => return bad_request("A super admin can't be deleted"),
        Ok(None) => {}
        Err(e) => {
            app_log!(error, error = %e, "Delete user: role check failed");
            return server_error("Query failed");
        }
    }

    // Workspaces they own: the ones only they belong to go with them; one that
    // others use and nobody else owns would be left without an owner.
    let owned = match tx
        .query(
            "SELECT t.id, t.name,
                    (SELECT count(*) FROM tenant_users o WHERE o.tenant_id = t.id AND lower(o.email) <> $1),
                    (SELECT count(*) FROM tenant_users o WHERE o.tenant_id = t.id AND lower(o.email) <> $1 AND o.role = 'owner')
               FROM tenants t JOIN tenant_users tu ON tu.tenant_id = t.id
              WHERE lower(tu.email) = $1 AND tu.role = 'owner'",
            &[&email],
        )
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            app_log!(error, error = %e, "Delete user: tenant check failed");
            return server_error("Query failed");
        }
    };
    let stranded: Vec<String> = owned
        .iter()
        .filter(|r| r.get::<_, i64>(2) > 0 && r.get::<_, i64>(3) == 0)
        .map(|r| r.get(1))
        .collect();
    if !stranded.is_empty() {
        return bad_request(&format!(
            "They are the only owner of {}, which others use: make someone else owner first",
            stranded.join(", ")
        ));
    }
    let solo: Vec<(String, String)> = owned
        .iter()
        .filter(|r| r.get::<_, i64>(2) == 0)
        .map(|r| (r.get(0), r.get(1)))
        .collect();

    let mut removed = serde_json::Map::new();
    for (label, sql) in PERSON_STEPS {
        match tx.execute(*sql, &[&email]).await {
            Ok(n) => {
                removed.insert((*label).to_string(), serde_json::json!(n));
            }
            Err(e) => {
                app_log!(error, error = %e, email = %email, step = %label, "Delete user: step failed, rolling back");
                return server_error(&format!("Failed while clearing {}: {}", label, e));
            }
        }
    }
    for (tenant_id, name) in &solo {
        for (label, sql) in cascade_steps() {
            if let Err(e) = tx.execute(sql.as_str(), &[tenant_id]).await {
                app_log!(error, error = %e, tenant_id = %tenant_id, step = %label, "Delete user: tenant step failed, rolling back");
                return server_error(&format!("Failed while deleting tenant {}: {}", name, e));
            }
        }
    }
    if removed.get("user_preferences").and_then(|v| v.as_u64()) == Some(0)
        && removed.get("subscriptions").and_then(|v| v.as_u64()) == Some(0)
    {
        return fail(actix_web::http::StatusCode::NOT_FOUND, "No such user");
    }
    if let Err(e) = tx.commit().await {
        app_log!(error, error = %e, email = %email, "Delete user: commit failed");
        return server_error("Commit failed");
    }

    let workspaces: Vec<&String> = solo.iter().map(|(_, n)| n).collect();
    app_log!(warn, email = %email, removed = ?removed, workspaces = ?workspaces, "User deleted by an administrator");
    HttpResponse::Ok().json(serde_json::json!({
        "success": true,
        "deleted": email,
        "workspaces_deleted": workspaces,
        "removed": removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(id: &str, price_cents: i64, currency: &str) -> plans::Plan {
        plans::Plan {
            id: id.into(),
            name: id.into(),
            description: String::new(),
            price_cents,
            currency: currency.into(),
            monthly_credits: 0,
            products: vec![],
            stripe_product_id: None,
            stripe_price_id: None,
            active: true,
            sort_order: 0,
        }
    }

    #[test]
    fn a_gift_takes_the_difference_off() {
        assert_eq!(gift_amount_off(&plan("basic", 900, "eur"), &plan("pro", 1900, "EUR")), Ok(1000));
    }

    #[test]
    fn a_gift_is_only_an_upgrade_in_one_currency() {
        assert!(gift_amount_off(&plan("pro", 1900, "eur"), &plan("basic", 900, "eur")).is_err());
        assert!(gift_amount_off(&plan("pro", 1900, "eur"), &plan("pro2", 1900, "eur")).is_err());
        assert!(gift_amount_off(&plan("basic", 900, "eur"), &plan("pro", 1900, "chf")).is_err());
    }
}

// ── Granting a licence by hand ───────────────────────────────────────────────

/// Most months a grant may run, and most credits one call may give.
const MAX_GRANT_MONTHS: i32 = 1200;
const MAX_GRANT_CREDITS: i64 = 100_000_000;

#[derive(Debug, Deserialize)]
pub struct GrantBody {
    pub email: String,
    pub plan_id: String,
    #[serde(default)]
    pub months: Option<i32>,
    #[serde(default)]
    pub credits: Option<i64>,
    #[serde(default)]
    pub send_email: bool,
}

/// Credits for a grant of `months` (None: for good) on a plan giving
/// `monthly` a month, when the admin names none. The owner plan gives 0 a
/// month, so it gets the script's 100 000.
fn default_grant_credits(monthly: i64, months: Option<i32>) -> i64 {
    if monthly <= 0 {
        return 100_000;
    }
    (monthly * i64::from(months.unwrap_or(120))).min(MAX_GRANT_CREDITS)
}

pub async fn grant_licence(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<GrantBody>,
) -> impl Responder {
    use crate::payment::subscription::{self, Grant};
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let months = body.months.filter(|m| *m != 0);
    if months.is_some_and(|m| !(1..=MAX_GRANT_MONTHS).contains(&m)) {
        return bad_request("Months: a whole number from 1 to 1200, or 0 for good");
    }
    let monthly = if body.plan_id == "owner" {
        0
    } else {
        match plans::get_plan(&store, &body.plan_id).await {
            Ok(Some(p)) => p.monthly_credits,
            Ok(None) => return bad_request("No such plan"),
            Err(e) => {
                app_log!(error, error = %e, "Plan lookup failed");
                return server_error("Query failed");
            }
        }
    };
    let credits = body.credits.unwrap_or_else(|| default_grant_credits(monthly, months));
    if !(0..=MAX_GRANT_CREDITS).contains(&credits) {
        return bad_request("Credits: a whole number from 0 to 100 000 000");
    }
    let grant = Grant { email: &body.email, plan_id: &body.plan_id, months, credits, send_email: body.send_email };
    match subscription::grant_licence(&store, grant).await {
        Ok(g) => HttpResponse::Ok().json(serde_json::json!({
            "success": true,
            "licence": g.licence,
            "subscription_id": g.subscription_id,
            "period_end": g.period_end,
            "credits": credits,
        })),
        Err(e) if e == "No such plan" || e.starts_with("That doesn't look") => bad_request(&e),
        Err(e) => {
            app_log!(error, error = %e, "Could not grant a licence");
            server_error("The licence could not be granted")
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TopUpBody {
    pub subscription_id: String,
    pub credits: i64,
}

pub async fn top_up_licence(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<TopUpBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    if !(1..=MAX_GRANT_CREDITS).contains(&body.credits) {
        return bad_request("Credits: a whole number from 1 to 100 000 000");
    }
    match crate::payment::subscription::top_up_granted(&store, &body.subscription_id, body.credits).await {
        Ok(Some((granted, used))) => {
            app_log!(warn, subscription_id = %body.subscription_id, credits = body.credits, "Granted licence topped up");
            HttpResponse::Ok().json(serde_json::json!({ "success": true, "credits_granted": granted, "credits_used": used }))
        }
        Ok(None) => bad_request("Only a licence granted by hand can be topped up: a paid plan and the free allowance refill each month"),
        Err(e) => {
            app_log!(error, error = %e, "Could not top up a licence");
            server_error("Query failed")
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RemoveBody {
    pub subscription_id: String,
}

pub async fn remove_licence(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<RemoveBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => return server_error("Database unavailable"),
    };
    match client
        .query_opt(
            "UPDATE subscriptions SET status = 'canceled', period_end = LEAST(period_end, NOW()), updated_at = NOW() \
              WHERE id = $1 AND licence IS NOT NULL AND stripe_customer_id = '' AND NOT is_free \
                AND status IN ('active', 'trialing') AND period_end > NOW() \
              RETURNING email",
            &[&body.subscription_id],
        )
        .await
    {
        Ok(Some(row)) => {
            app_log!(warn, subscription_id = %body.subscription_id, email = %row.get::<_, String>(0), "Granted licence removed by an administrator");
            HttpResponse::Ok().json(serde_json::json!({ "success": true }))
        }
        Ok(None) => bad_request(
            "Only a live licence granted by hand can be removed: cancel a paid plan in Stripe, and move a gift back to the free plan",
        ),
        Err(e) => {
            app_log!(error, error = %e, "Could not remove a licence");
            server_error("Update failed")
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RevealBody {
    pub subscription_id: String,
}

pub async fn reveal_licence(
    req: HttpRequest,
    store: web::Data<Arc<EndpointStore>>,
    body: web::Json<RevealBody>,
) -> impl Responder {
    if let Some(deny) = require_internal_secret(&req) {
        return deny;
    }
    let client = match store.get_admin_conn().await {
        Ok(c) => c,
        Err(_) => return server_error("Database unavailable"),
    };
    match client
        .query_opt(
            "SELECT licence FROM subscriptions \
              WHERE id = $1 AND licence IS NOT NULL \
                AND (gift_paid_plan_id IS NOT NULL OR (stripe_customer_id = '' AND NOT is_free))",
            &[&body.subscription_id],
        )
        .await
    {
        Ok(Some(row)) => {
            // Never the number itself.
            app_log!(warn, subscription_id = %body.subscription_id, "Licence number shown to an administrator");
            HttpResponse::Ok().json(serde_json::json!({ "success": true, "licence": row.get::<_, String>(0) }))
        }
        Ok(None) => fail(actix_web::http::StatusCode::NOT_FOUND, "Only the number of a gift or of a licence granted by hand can be shown"),
        Err(e) => {
            app_log!(error, error = %e, "Could not read a licence number");
            server_error("Query failed")
        }
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    #[test]
    fn a_grant_gets_the_monthly_credits_for_each_month() {
        assert_eq!(default_grant_credits(5_000, Some(12)), 60_000);
        assert_eq!(default_grant_credits(5_000, None), 600_000, "for good counts ten years");
        assert_eq!(default_grant_credits(0, Some(3)), 100_000, "the owner plan gives no monthly credits");
        assert_eq!(default_grant_credits(10_000_000, Some(1200)), MAX_GRANT_CREDITS);
    }
}

/// The remove route against a real database: which licences it ends is all in
/// its SQL. Run with a throwaway Postgres:
///   TEST_DATABASE_URL=postgres://app:app@localhost:55432/app \
///     cargo test --bin store -- --ignored remove_route
#[cfg(test)]
mod remove_route_db_tests {
    use super::*;
    use crate::payment::subscription::{grant_licence, licence_status, Grant};
    use actix_web::{test, App};

    const SECRET_VAR: &str = "API0_INTERNAL_SECRET";

    #[actix_web::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn the_remove_route_ends_one_granted_licence_and_nothing_else() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        if std::env::var(SECRET_VAR).unwrap_or_default().is_empty() {
            std::env::set_var(SECRET_VAR, "test-secret");
        }
        let secret = std::env::var(SECRET_VAR).unwrap();
        let store = Arc::new(EndpointStore::new(&url).await.expect("store"));
        let c = store.get_admin_conn().await.unwrap();
        let run = uuid::Uuid::new_v4().simple().to_string();
        let email = format!("remove-{run}@example.com");

        let grant = || Grant { email: &email, plan_id: "owner", months: Some(12), credits: 2_000, send_email: false };
        let removed = grant_licence(&store, grant()).await.unwrap();
        let kept = grant_licence(&store, grant()).await.unwrap();
        // The same person's gift (a free licence on a paid plan) and Stripe plan.
        let (gift, paid) = (format!("free_{run}"), format!("sub_{run}"));
        for (id, customer, is_free, gift_from) in [(&gift, "", true, Some("owner")), (&paid, "cus_test", false, None)] {
            c.execute(
                "INSERT INTO subscriptions (id, email, plan_id, stripe_customer_id, status, period_start, period_end, \
                                            credits_granted, licence, is_free, gift_paid_plan_id) \
                 VALUES ($1, $2, 'owner', $3, 'active', NOW(), NOW() + INTERVAL '1 month', 2000, $1, $4, $5)",
                &[id, &email, &customer, &is_free, &gift_from],
            )
            .await
            .unwrap();
        }

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(Arc::clone(&store)))
                .route("/api/admin/licences/remove", web::post().to(remove_licence)),
        )
        .await;
        let remove = |id: &str, secret: Option<&str>| {
            let mut req = test::TestRequest::post()
                .uri("/api/admin/licences/remove")
                .set_json(serde_json::json!({ "subscription_id": id }));
            if let Some(s) = secret {
                req = req.insert_header(("X-Internal-Secret", s));
            }
            let app = &app;
            async move { test::call_service(app, req.to_request()).await.status().as_u16() }
        };
        let live = || async {
            c.query(
                "SELECT id FROM subscriptions WHERE email = $1 AND status = 'active' AND period_end > NOW() ORDER BY id",
                &[&email],
            )
            .await
            .unwrap()
            .iter()
            .map(|r| r.get::<_, String>(0))
            .collect::<Vec<_>>()
        };
        let sorted = |ids: &[&String]| {
            let mut ids: Vec<String> = ids.iter().map(|s| s.to_string()).collect();
            ids.sort();
            ids
        };
        let all = sorted(&[&removed.subscription_id, &kept.subscription_id, &gift, &paid]);

        // Refused, and nothing ends: no secret, a gift, a Stripe plan, an unknown id.
        assert_eq!(remove(&removed.subscription_id, None).await, 401);
        assert_eq!(remove(&gift, Some(&secret)).await, 400, "a gift is the licence that refills");
        assert_eq!(remove(&paid, Some(&secret)).await, 400, "Stripe would go on billing it");
        assert_eq!(remove("grant_unknown", Some(&secret)).await, 400);
        assert_eq!(live().await, all);

        // The granted one ends at once; the person's others stay.
        assert_eq!(remove(&removed.subscription_id, Some(&secret)).await, 200);
        assert_eq!(live().await, sorted(&[&kept.subscription_id, &gift, &paid]));
        let ended = licence_status(&store, &removed.licence).await.unwrap().expect("the row stays, for the history");
        assert!(!ended.active);
        assert_eq!(ended.status, "canceled");
        assert!(licence_status(&store, &kept.licence).await.unwrap().unwrap().active);
        assert_eq!(remove(&removed.subscription_id, Some(&secret)).await, 400, "already ended");

        c.execute("DELETE FROM subscriptions WHERE email = $1", &[&email]).await.unwrap();
    }
}

/// The reveal route against a real database: whose number it gives is all in
/// its SQL. Run with a throwaway Postgres:
///   TEST_DATABASE_URL=postgres://app:app@localhost:55432/app \
///     cargo test --bin store -- --ignored reveal_route
#[cfg(test)]
mod reveal_route_db_tests {
    use super::*;
    use crate::payment::subscription::{grant_licence, Grant};
    use actix_web::{test, App};

    const SECRET_VAR: &str = "API0_INTERNAL_SECRET";

    #[actix_web::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn the_reveal_route_gives_only_a_gifts_or_a_granted_licences_number() {
        let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
        if std::env::var(SECRET_VAR).unwrap_or_default().is_empty() {
            std::env::set_var(SECRET_VAR, "test-secret");
        }
        let secret = std::env::var(SECRET_VAR).unwrap();
        let store = Arc::new(EndpointStore::new(&url).await.expect("store"));
        let c = store.get_admin_conn().await.unwrap();
        let run = uuid::Uuid::new_v4().simple().to_string();
        let email = |who: &str| format!("reveal-{who}-{run}@example.com");
        let id = |who: &str| format!("{who}_{run}");
        let number = |who: &str| format!("NUMBER-{who}-{run}");

        let holder = email("granted");
        let granted =
            grant_licence(&store, Grant { email: &holder, plan_id: "owner", months: None, credits: 10, send_email: false })
                .await
                .unwrap();
        // One email each: an email has a single free licence.
        for (who, customer, is_free, gift_from) in [
            ("gift", "", true, Some("owner")),
            ("stripegift", "cus_test", false, Some("owner")),
            ("free", "", true, None),
            ("paid", "cus_test", false, None),
        ] {
            c.execute(
                "INSERT INTO subscriptions (id, email, plan_id, stripe_customer_id, status, period_start, period_end, \
                                            credits_granted, licence, is_free, gift_paid_plan_id) \
                 VALUES ($1, $2, 'owner', $3, 'active', NOW(), NOW() + INTERVAL '1 month', 10, $4, $5, $6)",
                &[&id(who), &email(who), &customer, &number(who), &is_free, &gift_from],
            )
            .await
            .unwrap();
        }

        let app = test::init_service(
            App::new()
                .app_data(web::Data::new(Arc::clone(&store)))
                .route("/api/admin/licences/reveal", web::post().to(reveal_licence)),
        )
        .await;
        // The status, and the number when one is given.
        let reveal = |id: String, secret: Option<&str>| {
            let mut req = test::TestRequest::post()
                .uri("/api/admin/licences/reveal")
                .set_json(serde_json::json!({ "subscription_id": id }));
            if let Some(s) = secret {
                req = req.insert_header(("X-Internal-Secret", s));
            }
            let app = &app;
            async move {
                let res = test::call_service(app, req.to_request()).await;
                let status = res.status().as_u16();
                let body: serde_json::Value = test::read_body_json(res).await;
                (status, body["licence"].as_str().map(str::to_string))
            }
        };

        let s = Some(secret.as_str());
        assert_eq!(reveal(granted.subscription_id.clone(), s).await, (200, Some(granted.licence.clone())));
        assert_eq!(reveal(id("gift"), s).await, (200, Some(number("gift"))));
        assert_eq!(reveal(id("stripegift"), s).await, (200, Some(number("stripegift"))));

        // Refused, without the number.
        assert_eq!(reveal(id("paid"), s).await, (404, None), "a paying customer's number stays theirs");
        assert_eq!(reveal(id("free"), s).await, (404, None));
        assert_eq!(reveal(id("unknown"), s).await, (404, None));
        assert_eq!(reveal(id("gift"), None).await, (401, None));
        assert_eq!(reveal(id("gift"), Some("guess")).await, (401, None));

        c.execute("DELETE FROM subscriptions WHERE email LIKE $1", &[&format!("reveal-%-{run}@example.com")]).await.unwrap();
    }
}
