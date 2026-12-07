//! The request's scope (spec 9.2): the platform, or the connected account a header names.
//!
//! - `/v1/`: `Stripe-Account` or `Stripe-Context`; both present and different,
//!   `Stripe-Account` wins (assumed: G.1 saw no error, and did not read which won).
//! - `/v2/`: `Stripe-Context` only; `Stripe-Account` is ignored (G.1).
//! - Header names are case-insensitive (HTTP). An empty value is no header. A header given
//!   more than once is read as its values joined by `", "` (the combined field value of
//!   RFC 9110 5.3), which names no account: `account_invalid` (assumed).
//! - `Stripe-Account` takes an account ID. `Stripe-Context` takes an account ID or the
//!   path form `{platform}/{account}` a connected account's events carry (D.6); a path
//!   form whose platform part is not this platform, or a path form in `Stripe-Account`, is
//!   `account_invalid` (assumed: Stripe defines the path form for `Stripe-Context` only).
//!   The platform's own ID is the platform's scope.
//! - An account the platform has not, or no longer has, connected (or a value that is no
//!   account ID) is 403 `account_invalid` (`ApiError::account_invalid`), on every path,
//!   events included (I.5, E.7).
//! - In a connected account's scope, the endpoints only the platform may call are 400:
//!   every path under `/v1/accounts`, whether or not it exists (G.3 for the list and its
//!   message; the status, and the retrieve, are assumed), and the webhook destinations
//!   (G.3 saw `/v1/webhook_endpoints` refused as "not permitted"; the status, the rest of
//!   the message, and `/v2/core/event_destinations` are assumed).
//!
//! The gate judges the scope (`select`) so that its errors come before a path's, but a
//! handler's own lock may run a disconnect the clock had due (wall mode): a handler reads
//! the world only in the scope `Scope::resolve` gives it under that lock, so a request
//! never answers with the data of an account that is no longer connected.

use axum::extract::Request;
use axum::http::HeaderMap;
use ductkit_stripe_world::{AccountId, World};

use crate::api::error::ApiError;
use crate::handle::Shared;

/// The message of an accounts endpoint called in a connected account's scope (G.3).
const ACCOUNTS_PLATFORM_ONLY: &str =
    "You cannot access the connected accounts of your platform's connected accounts";

/// The message of a webhook destination endpoint called in a connected account's scope:
/// G.3 recorded "not permitted"; the rest is assumed.
const DESTINATIONS_PLATFORM_ONLY: &str = "Webhook endpoints and event destinations are managed by the platform: this request is \
     not permitted for a connected account.";

/// The scope a request names, as the gate judged it. Its account is read only through
/// `resolve`, under the lock the handler reads the world with.
#[derive(Clone, Debug)]
pub(crate) struct Scope {
    id: AccountId,
    /// The header value that named a connected account; `None` for the platform.
    given: Option<String>,
}

impl Scope {
    /// The account the request names, as the gate judged it: for keying what is counted per
    /// scope (the fault ordinals), never for reading the world, which goes through `resolve`.
    pub(crate) fn key(&self) -> &AccountId {
        &self.id
    }

    /// The account whose objects and events the request reads, judged in `world` as the
    /// handler holds it: the platform, or a connected account that is still connected.
    pub(crate) fn resolve(&self, world: &World) -> Result<AccountId, ApiError> {
        match &self.given {
            Some(given) if !world.is_connected(&self.id) => Err(ApiError::account_invalid(given)),
            _ => Ok(self.id.clone()),
        }
    }
}

/// The scope `req` runs in. Takes the world lock only when a header names an account.
pub(crate) fn select(shared: &Shared, req: &Request) -> Result<Scope, ApiError> {
    let path = req.uri().path();
    let platform = &shared.platform;
    let Some(named) = named(req.headers(), path.starts_with("/v2/")) else {
        return Ok(Scope {
            id: platform.clone(),
            given: None,
        });
    };
    let id = match (named.header, named.value.split_once('/')) {
        (CONTEXT, Some((p, account))) if p == platform.as_str() => account,
        (_, Some(_)) => return Err(ApiError::account_invalid(&named.value)),
        (_, None) => named.value.as_str(),
    };
    let id = AccountId::parse(id).ok_or_else(|| ApiError::account_invalid(&named.value))?;
    if id == *platform {
        return Ok(Scope { id, given: None });
    }
    let scope = Scope {
        id,
        given: Some(named.value),
    };
    scope.resolve(&shared.lock().world)?;
    if path == "/v1/accounts" || path.starts_with("/v1/accounts/") {
        return Err(ApiError::platform_only(ACCOUNTS_PLATFORM_ONLY));
    }
    if path.starts_with("/v1/webhook_endpoints") || path.starts_with("/v2/core/event_destinations")
    {
        return Err(ApiError::platform_only(DESTINATIONS_PLATFORM_ONLY));
    }
    Ok(scope)
}

const ACCOUNT: &str = "Stripe-Account";
const CONTEXT: &str = "Stripe-Context";

/// The header that selects the scope and its value.
struct Named {
    header: &'static str,
    value: String,
}

/// The header that selects the scope, if one does: on `/v2/` only `Stripe-Context`, on
/// `/v1/` `Stripe-Account` first. Empty values count as absent; a repeated header's values
/// are joined by `", "`.
fn named(headers: &HeaderMap, v2: bool) -> Option<Named> {
    let value = |header: &'static str| {
        let values: Vec<String> = headers
            .get_all(header)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_string())
            .collect();
        let value = values.join(", ");
        (!value.is_empty()).then_some(Named { header, value })
    };
    if v2 {
        value(CONTEXT)
    } else {
        value(ACCOUNT).or_else(|| value(CONTEXT))
    }
}
