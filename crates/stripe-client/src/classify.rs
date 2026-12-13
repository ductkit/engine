//! The mapping from a response to an `Outcome` and a retry decision (design section 8.1).

use ductkit_ratelimit::{Effect, Health, NodePath, Outcome};
use ductkit_stripe_schema::ApiVersion;

use crate::api::{ApiError, ApiErrorKind, RateLimitReason, StripeResponse, StripeTransportError};
use crate::resource::{Resource, base_name};
use crate::scope::{Account, AccountId, Scope};
use crate::types::{ClientError, Cursor, ListParams};

/// The kind of request.
#[derive(Clone, Copy)]
pub(crate) enum Call<'a> {
    /// A retrieve of an object of a resource.
    Retrieve,
    /// The retrieve of `/v1/account`.
    OwnAccount,
    /// A request for a page of a sub-list (design section 7).
    SubList,
    /// A list of a resource.
    List {
        resource: Resource,
        params: &'a ListParams,
        version: ApiVersion,
    },
}

/// What one attempt gave.
pub(crate) enum Attempt {
    Response(StripeResponse),
    Transport(StripeTransportError),
    TimedOut,
}

/// How a request ends, if it is not retried.
pub(crate) enum End {
    /// A 2xx response.
    Body(StripeResponse),
    /// A 404 `resource_missing` on a retrieve.
    NotFound,
    Fail(Failure),
}

/// A failed attempt.
pub(crate) enum Failure {
    Api(Box<ApiError>),
    Transport(StripeTransportError),
    TimedOut,
    Unauthorized(Box<ApiError>),
    AccountInvalid(AccountId, Box<ApiError>),
    ParentNotFound {
        resource: Resource,
        param: String,
        id: String,
    },
    CursorNotFound {
        resource: Resource,
        cursor: Cursor,
    },
}

impl Failure {
    pub(crate) fn into_error(self, attempts: u32) -> ClientError {
        match self {
            Failure::Api(error) => ClientError::Api { error, attempts },
            Failure::Transport(error) => ClientError::Transport { error, attempts },
            Failure::TimedOut => ClientError::TimedOut { attempts },
            Failure::Unauthorized(e) => ClientError::Unauthorized(e),
            Failure::AccountInvalid(account, error) => {
                ClientError::AccountInvalid { account, error }
            }
            Failure::ParentNotFound {
                resource,
                param,
                id,
            } => ClientError::ParentNotFound {
                resource,
                param,
                id,
            },
            Failure::CursorNotFound { resource, cursor } => {
                ClientError::CursorNotFound { resource, cursor }
            }
        }
    }
}

/// The outcome for the limiter and the decision.
pub(crate) struct Verdict {
    pub outcome: Outcome,
    pub retry: bool,
    /// True for a lock time-out or a resource-specific 429: the delay uses `lock_base_ms`.
    pub lock: bool,
    pub end: End,
}

/// The request whose attempt the classification judges.
pub(crate) struct Ctx<'a> {
    pub scope: &'a Scope,
    pub leaf: &'a NodePath,
    /// The path of the route, for the endpoint key.
    pub route: &'a str,
    pub call: Call<'a>,
}

fn outcome(health: Health, effects: Vec<Effect>) -> Outcome {
    effects.into_iter().fold(
        Outcome {
            health,
            effects: Vec::new(),
        },
        Outcome::with,
    )
}

/// Classifies one attempt. The first row of the table of design section 8.1 that matches
/// wins. `Stripe-Should-Retry` wins over the Retry column.
pub(crate) fn classify(ctx: &Ctx<'_>, attempt: Attempt) -> Verdict {
    let verdict = |health, effects, retry, end| Verdict {
        outcome: outcome(health, effects),
        retry,
        lock: false,
        end,
    };
    let response = match attempt {
        Attempt::TimedOut => {
            return verdict(Health::Fault, vec![], true, End::Fail(Failure::TimedOut));
        }
        Attempt::Transport(e) => {
            let (health, retry) = if e.is_retryable() {
                (Health::Fault, true)
            } else {
                (Health::Neutral, false)
            };
            return verdict(health, vec![], retry, End::Fail(Failure::Transport(e)));
        }
        Attempt::Response(r) if r.status.is_success() => {
            return verdict(Health::Success, vec![], false, End::Body(r));
        }
        Attempt::Response(r) => r,
    };
    let e = Box::new(ApiError::from_response(response));
    let account = &ctx.scope.account;
    let account_key = || account.limit_key();
    let endpoint_key = || account.endpoint_key(ctx.route);
    let status = e.status.as_u16();
    let code = e.code.as_deref();
    let mut v = match status {
        429 => {
            let (effects, lock) = match &e.kind {
                ApiErrorKind::LockTimeout
                | ApiErrorKind::RateLimited(Some(RateLimitReason::ResourceSpecific)) => {
                    (vec![], true)
                }
                ApiErrorKind::RateLimited(Some(RateLimitReason::GlobalConcurrency)) => {
                    (vec![Effect::ConcurrencyExceeded(account_key())], false)
                }
                ApiErrorKind::RateLimited(Some(RateLimitReason::EndpointRate)) => {
                    (vec![Effect::RateExceeded(endpoint_key())], false)
                }
                ApiErrorKind::RateLimited(Some(RateLimitReason::EndpointConcurrency)) => {
                    (vec![Effect::ConcurrencyExceeded(endpoint_key())], false)
                }
                // `global-rate`, no reason, or a reason that this crate does not know.
                _ => (vec![Effect::RateExceeded(account_key())], false),
            };
            let mut v = verdict(
                Health::Neutral,
                effects,
                true,
                End::Fail(Failure::Api(e.clone())),
            );
            v.lock = lock;
            v
        }
        409 | 424 => verdict(
            Health::Neutral,
            vec![],
            true,
            End::Fail(Failure::Api(e.clone())),
        ),
        500..=599 => verdict(
            Health::Fault,
            vec![],
            true,
            End::Fail(Failure::Api(e.clone())),
        ),
        404 if code == Some("resource_missing") && matches!(ctx.call, Call::Retrieve) => {
            return verdict(Health::Success, vec![], false, End::NotFound);
        }
        400 | 404 if matches!(ctx.call, Call::SubList) => verdict(
            Health::Neutral,
            vec![],
            false,
            End::Fail(Failure::Api(e.clone())),
        ),
        400 | 404 => match list_failure(&ctx.call, &e) {
            Some(f) => verdict(Health::Neutral, vec![], false, End::Fail(f)),
            None => {
                let effects = if ctx.scope.work.is_bulk_resource() {
                    vec![Effect::Backoff(ctx.leaf.clone())]
                } else {
                    vec![]
                };
                verdict(
                    Health::Neutral,
                    effects,
                    false,
                    End::Fail(Failure::Api(e.clone())),
                )
            }
        },
        401 | 403
            if code == Some("account_invalid") && matches!(account, Account::Connected(_)) =>
        {
            let Account::Connected(id) = account else {
                unreachable!()
            };
            verdict(
                Health::Neutral,
                vec![Effect::Backoff(account.node())],
                false,
                End::Fail(Failure::AccountInvalid(id.clone(), e.clone())),
            )
        }
        401 => verdict(
            Health::Neutral,
            vec![],
            false,
            End::Fail(Failure::Unauthorized(e.clone())),
        ),
        _ => verdict(
            Health::Neutral,
            vec![],
            false,
            End::Fail(Failure::Api(e.clone())),
        ),
    };
    if let Some(retry) = e.should_retry {
        v.retry = retry;
    }
    v
}

/// The rows of a list: a missing parent or filter object, or a cursor that the list does not
/// accept.
fn list_failure(call: &Call<'_>, e: &ApiError) -> Option<Failure> {
    let Call::List {
        resource,
        params,
        version,
    } = *call
    else {
        return None;
    };
    let param = e.param.as_deref()?;
    if e.code.as_deref() == Some("resource_missing")
        && let Some((param, id)) = parent_of(resource, params, version, param)
    {
        return Some(Failure::ParentNotFound {
            resource,
            param,
            id,
        });
    }
    if let Some(cursor) = &params.cursor
        && matches!(
            param,
            "starting_after" | "ending_before" | "invoice_payment"
        )
    {
        return Some(Failure::CursorNotFound {
            resource,
            cursor: cursor.clone(),
        });
    }
    None
}

/// The parent or filter that `param` names, and its value.
fn parent_of(
    resource: Resource,
    params: &ListParams,
    version: ApiVersion,
    param: &str,
) -> Option<(String, String)> {
    let spec = resource.spec();
    let parent = || {
        let name = spec.list_parent?;
        Some((name.to_owned(), params.parent.clone()?))
    };
    let filters = || {
        params
            .filters
            .iter()
            .filter_map(|(name, value)| Some((base_name(name)?, name.as_str(), value)))
    };
    let by_error_param = |p: &str| {
        filters().find_map(|(base, name, value)| {
            let f = spec.filter(base, version)?;
            (f.error_param == Some(p)).then(|| (name.to_owned(), value.clone()))
        })
    };
    if spec.list_parent == Some(param) {
        return parent();
    }
    if param == "id" {
        return parent().or_else(|| by_error_param("id"));
    }
    filters()
        .find(|(_, name, _)| *name == param)
        .or_else(|| filters().find(|(base, _, _)| *base == param))
        .map(|(_, name, value)| (name.to_owned(), value.clone()))
        .or_else(|| by_error_param(param))
}
