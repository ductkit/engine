//! The request's scope (spec 9.2): the platform, or the connected account a header names.
//!
//! - `/v1/`: `Stripe-Account` or `Stripe-Context`; both present and different,
//!   `Stripe-Account` wins (assumed: G.1 saw no error, and did not read which won).
//! - `/v2/`: `Stripe-Context` only; `Stripe-Account` is ignored (G.1).
//! - An empty value is no header. A `Stripe-Context` value is an account ID or the path
//!   form `{platform}/{account}` a connected account's events carry (assumed: the path
//!   form is what `context` shows, D.6); the platform's own ID is the platform's scope.
//! - An account the platform has not, or no longer has, connected (or a value that is no
//!   account ID) is 403 `account_invalid` (`ApiError::account_invalid`), on every path,
//!   events included (I.5, E.7).
//! - In a connected account's scope, the endpoints only the platform may call are 400:
//!   `/v1/accounts` and `/v1/accounts/{id}` (G.3 for the list; the retrieve is assumed),
//!   and the webhook destinations (G.3 saw `/v1/webhook_endpoints` refused; the status
//!   and message, and `/v2/core/event_destinations`, are assumed).

use axum::extract::Request;
use axum::http::HeaderMap;
use ductkit_stripe_world::AccountId;

use crate::api::error::ApiError;
use crate::handle::Shared;

/// The message of an accounts endpoint called in a connected account's scope.
pub(crate) const ACCOUNTS_PLATFORM_ONLY: &str =
    "Accounts endpoints must be called by the platform.";

/// The message of a webhook destination endpoint called in a connected account's scope.
const DESTINATIONS_PLATFORM_ONLY: &str = "Webhook endpoints and event destinations are managed by the platform: this request is \
     not permitted for a connected account.";

/// The scope `req` runs in.
pub(crate) fn select(shared: &Shared, req: &Request) -> Result<AccountId, ApiError> {
    let path = req.uri().path();
    let given = named(req.headers(), path.starts_with("/v2/"));
    let sim = shared.lock();
    let world = &sim.world;
    let platform = world.platform().clone();
    let Some(given) = given else {
        return Ok(platform);
    };
    let id = match given.split_once('/') {
        Some((p, account)) if p == platform.as_str() => account,
        Some(_) => return Err(ApiError::account_invalid(&given)),
        None => given.as_str(),
    };
    let scope = AccountId::parse(id).ok_or_else(|| ApiError::account_invalid(&given))?;
    if scope == platform {
        return Ok(platform);
    }
    if !world.is_connected(&scope) {
        return Err(ApiError::account_invalid(&given));
    }
    if path == "/v1/accounts" || path.starts_with("/v1/accounts/") {
        return Err(ApiError::platform_only(ACCOUNTS_PLATFORM_ONLY));
    }
    if path.starts_with("/v1/webhook_endpoints") || path.starts_with("/v2/core/event_destinations")
    {
        return Err(ApiError::platform_only(DESTINATIONS_PLATFORM_ONLY));
    }
    Ok(scope)
}

/// The value of the header that selects the scope, if one does: on `/v2/` only
/// `Stripe-Context`, on `/v1/` `Stripe-Account` first. Empty values count as absent.
fn named(headers: &HeaderMap, v2: bool) -> Option<String> {
    let value = |name: &str| {
        headers
            .get(name)
            .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_string())
            .filter(|v| !v.is_empty())
    };
    if v2 {
        value("Stripe-Context")
    } else {
        value("Stripe-Account").or_else(|| value("Stripe-Context"))
    }
}
