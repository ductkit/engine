//! HTTP implementation of core's `StripeApi` port.
//!
//! Every request fetches the key from `Secrets` (the caching wrapper sits in
//! front), sends `Stripe-Context` for a connected scope, and maps failures with
//! [`errors`]. Retrying and rate limiting belong to the throttle around it.

pub mod errors;
mod events;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use ductkit_core::registry::{self, List, Retrieve};
use ductkit_core::{
    AccountId, ApiVersion, EventPage, EventsRequest, ListRequest, Page, PortError, PortErrorKind,
    RetrieveRequest, Retrieved, Scope, Secret, SecretRef, Secrets, StripeApi,
};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;

/// Where and how to reach Stripe.
#[derive(Debug, Clone)]
pub struct HttpStripeConfig {
    /// `https://api.stripe.com` in production; the mock's `api_url()` in tests.
    pub base_url: String,
    /// The secret key.
    pub key: SecretRef,
    /// Limit on one whole request, response body included.
    pub request_timeout: Duration,
}

impl HttpStripeConfig {
    /// Production Stripe with the default 30 s request timeout.
    pub fn new(key: SecretRef) -> Self {
        Self {
            base_url: "https://api.stripe.com".into(),
            key,
            request_timeout: Duration::from_secs(30),
        }
    }
}

/// `StripeApi` over HTTP.
pub struct HttpStripe {
    http: reqwest::Client,
    config: HttpStripeConfig,
    secrets: Arc<dyn Secrets>,
}

/// One response, read whole.
struct Response {
    status: StatusCode,
    headers: HeaderMap,
    body: Vec<u8>,
}

impl Response {
    /// The JSON body of a success; the mapped error otherwise.
    fn json(self) -> Result<Value, PortError> {
        if !self.status.is_success() {
            return Err(errors::from_response(
                self.status,
                &self.headers,
                &self.body,
            ));
        }
        errors::parse_json(self.status, &self.headers, &self.body)
    }

    fn malformed(&self, what: &str) -> PortError {
        errors::malformed(self.status, &self.headers, what)
    }
}

impl HttpStripe {
    pub fn new(config: HttpStripeConfig, secrets: Arc<dyn Secrets>) -> Result<Self, PortError> {
        reqwest::Url::parse(&config.base_url).map_err(|e| {
            PortError::new(
                PortErrorKind::Invalid,
                format!("bad Stripe base URL {:?}: {e}", config.base_url),
            )
        })?;
        let http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .user_agent(concat!("ductkit-engine/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|e| {
                PortError::new(
                    PortErrorKind::Other,
                    format!("cannot build HTTP client: {e}"),
                )
            })?;
        Ok(Self {
            http,
            config,
            secrets,
        })
    }

    /// `GET path?query` in `scope`.
    ///
    /// A 401 is reported to `Secrets` so it can refresh (design 7.7); if the secret
    /// then has a new version, the request is sent once more with it. A 401 on that
    /// try is reported too and returned, as is a 401 with no new version.
    async fn get(
        &self,
        scope: &Scope,
        path: &str,
        query: &[(String, String)],
        version: Option<&ApiVersion>,
    ) -> Result<Response, PortError> {
        let mut secret = self.secrets.get(&self.config.key).await?;
        let mut retried = false;
        loop {
            let resp = self.send(&secret, scope, path, query, version).await?;
            if resp.status != StatusCode::UNAUTHORIZED {
                return Ok(resp);
            }
            let err = errors::from_response(resp.status, &resp.headers, &resp.body);
            if let Err(report) = self
                .secrets
                .report_rejected(&self.config.key, &secret.version)
                .await
            {
                return Err(PortError::new(
                    err.kind,
                    format!("{} (reporting the rejection failed: {report})", err.message),
                ));
            }
            if retried {
                return Err(err);
            }
            let refreshed = self.secrets.get(&self.config.key).await?;
            if refreshed.version == secret.version {
                return Err(err);
            }
            secret = refreshed;
            retried = true;
        }
    }

    /// One `GET` with the first value of `secret`.
    async fn send(
        &self,
        secret: &Secret,
        scope: &Scope,
        path: &str,
        query: &[(String, String)],
        version: Option<&ApiVersion>,
    ) -> Result<Response, PortError> {
        let key = secret.values.first().ok_or_else(|| {
            PortError::new(
                PortErrorKind::Invalid,
                format!("secret {} has no value", self.config.key.0),
            )
        })?;
        let mut url = format!("{}{path}", self.config.base_url.trim_end_matches('/'));
        if !query.is_empty() {
            let mut q = form_urlencoded::Serializer::new(String::new());
            for (k, v) in query {
                q.append_pair(k, v);
            }
            url.push('?');
            url.push_str(&q.finish());
        }
        let mut req = self.http.get(url).bearer_auth(key.expose());
        if let Scope::Connected(acct) = scope {
            req = req.header("Stripe-Context", &acct.0);
        }
        if let Some(v) = version {
            req = req.header("Stripe-Version", &v.0);
        }
        let resp = req.send().await.map_err(|e| errors::from_transport(&e))?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp
            .bytes()
            .await
            .map_err(|e| errors::from_transport(&e))?
            .to_vec();
        Ok(Response {
            status,
            headers,
            body,
        })
    }
}

fn invalid(message: impl Into<String>) -> PortError {
    PortError::new(PortErrorKind::Invalid, message)
}

/// Percent-encodes everything but RFC 3986 unreserved characters, so an ID
/// cannot change the path it is put in.
fn encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Splits a registry path into its path and its fixed query, filling in `{name}`
/// with `value` (already decoded) in either.
fn fill(template: &str, name: &str, value: &str) -> (String, Vec<(String, String)>) {
    let (path, query) = template.split_once('?').unwrap_or((template, ""));
    let path = path.replace(name, &encode_segment(value));
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (k.to_string(), v.replace(name, value))
        })
        .collect();
    (path, query)
}

#[async_trait]
impl StripeApi for HttpStripe {
    async fn account(&self) -> Result<AccountId, PortError> {
        let resp = self.get(&Scope::Platform, "/v1/account", &[], None).await?;
        let malformed = resp.malformed("no account `id`");
        let v = resp.json()?;
        v["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(|id| AccountId(id.to_string()))
            .ok_or(malformed)
    }

    async fn retrieve(&self, req: &RetrieveRequest) -> Result<Retrieved, PortError> {
        let Retrieve::Direct { path } = registry::info(req.kind).retrieve else {
            return Err(invalid(format!(
                "{} has no retrieve endpoint",
                req.kind.as_str()
            )));
        };
        let (path, query) = fill(path, "{id}", &req.id);
        let resp = self
            .get(&req.scope, &path, &query, Some(&req.api_version))
            .await?;
        if resp.status == StatusCode::NOT_FOUND
            && errors::error_code(&resp.body).as_deref() == Some("resource_missing")
        {
            return Ok(Retrieved::NotFound);
        }
        let malformed = resp.malformed("the object is not a JSON object");
        let v = resp.json()?;
        if !v.is_object() {
            return Err(malformed);
        }
        Ok(if v["deleted"] == Value::Bool(true) {
            Retrieved::DeletedStub
        } else {
            Retrieved::Live(v)
        })
    }

    async fn list(&self, req: &ListRequest) -> Result<Page, PortError> {
        let (path, mut query) = match registry::info(req.kind).list {
            List::TopLevel { path, params } => (
                path.to_string(),
                params
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            ),
            List::OfParent { path, .. } => {
                let parent = req.parent_id.as_deref().ok_or_else(|| {
                    invalid(format!("listing {} needs a parent_id", req.kind.as_str()))
                })?;
                fill(path, "{parent}", parent)
            }
        };
        query.push(("limit".into(), req.limit.to_string()));
        if let Some(c) = &req.cursor {
            query.push(("starting_after".into(), c.clone()));
        }
        let resp = self
            .get(&req.scope, &path, &query, Some(&req.api_version))
            .await?;
        let (status, headers) = (resp.status, resp.headers.clone());
        let v = resp.json()?;
        let bad = |what: &str| errors::malformed(status, &headers, what);
        let items = v["data"].as_array().ok_or_else(|| bad("no `data` array"))?;
        let has_more = v["has_more"]
            .as_bool()
            .ok_or_else(|| bad("no `has_more`"))?;
        let next_cursor = if has_more {
            let last = items
                .last()
                .and_then(|i| i["id"].as_str())
                .ok_or_else(|| bad("`has_more` without a last item `id`"))?;
            Some(last.to_string())
        } else {
            None
        };
        Ok(Page {
            items: items.clone(),
            next_cursor,
        })
    }

    async fn events(&self, req: &EventsRequest) -> Result<EventPage, PortError> {
        let (path, query) = events::query(req);
        let resp = self.get(&req.scope, path, &query, None).await?;
        let (status, headers) = (resp.status, resp.headers.clone());
        let v = resp.json()?;
        events::page(req.stream, &v).map_err(|what| errors::malformed(status, &headers, &what))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_paths_are_filled_and_split() {
        assert_eq!(
            fill("/v1/customers/{id}", "{id}", "cus_1"),
            ("/v1/customers/cus_1".to_string(), vec![])
        );
        assert_eq!(
            fill(
                "/v1/subscription_items?subscription={parent}",
                "{parent}",
                "sub_1"
            ),
            (
                "/v1/subscription_items".to_string(),
                vec![("subscription".to_string(), "sub_1".to_string())]
            )
        );
        assert_eq!(
            fill("/v1/invoices/{parent}/lines", "{parent}", "in/../x y").0,
            "/v1/invoices/in%2F..%2Fx%20y/lines"
        );
    }
}
