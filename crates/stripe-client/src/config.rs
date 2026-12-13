//! The configuration of the client and its validation (design section 9).

use std::fmt;

use ductkit_ratelimit::{ConfigProblem, LimiterConfig, NodeConfig, Policy};
use ductkit_stripe_schema::ApiVersion;
use serde::{Deserialize, Serialize};

use crate::scope::Work;

/// The configuration of a [`StripeClient`](crate::StripeClient).
///
/// No field has a default. Durations are integers in milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    /// The version of each request.
    pub api_version: ApiVersion,
    /// The rate limiter. It must have the shape of design section 4.3.
    pub limiter: LimiterConfig,
    /// The retries of each kind of work.
    pub retry: RetryConfigs,
    /// The seed of the random numbers for the delays of the retries. None: a random seed.
    /// The limiter has its own seed in `limiter.seed`. Like the seed of the limiter, a change
    /// has no effect after the start.
    pub seed: Option<u64>,
}

/// The retry settings of each kind of work. A connected account uses the settings of its
/// work.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfigs {
    pub event_poll: RetryConfig,
    pub entity_fetch: RetryConfig,
    pub backfill: RetryConfig,
    pub sweep: RetryConfig,
}

/// The retry settings of one kind of work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryConfig {
    /// The maximum number of attempts, the first included. At least 1.
    pub max_attempts: u32,
    pub base_ms: u64,
    pub cap_ms: u64,
    /// The base of the delay after a lock time-out or a resource-specific 429.
    pub lock_base_ms: u64,
    /// The time limit of one attempt.
    pub attempt_timeout_ms: u64,
}

impl RetryConfigs {
    /// The settings of a kind of work.
    pub fn for_work(&self, work: &Work) -> &RetryConfig {
        match work {
            Work::EventPoll => &self.event_poll,
            Work::EntityFetch => &self.entity_fetch,
            Work::Backfill(_) => &self.backfill,
            Work::Sweep(_) => &self.sweep,
        }
    }
}

/// A configuration that is not valid. It holds each problem and its path.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub struct ConfigError {
    pub problems: Vec<ConfigProblem>,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the Stripe client configuration is not valid")?;
        for (i, p) in self.problems.iter().enumerate() {
            write!(f, "{} {p}", if i == 0 { ":" } else { ";" })?;
        }
        Ok(())
    }
}

impl ClientConfig {
    /// Checks the configuration (design section 9.3): the limiter's own validation, the shape of
    /// section 4.3, the limit keys of section 4.4 and each `RetryConfig`. Returns each problem
    /// with its path.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        if let Err(e) = self.limiter.validate() {
            problems.extend(e.problems.into_iter().map(|p| ConfigProblem {
                path: format!("limiter.{}", p.path),
                message: p.message,
            }));
        }
        check_shape(&self.limiter.root, &mut problems);
        for prefix in ["account:", "endpoint:"] {
            if !self.limiter.limit_templates.contains_key(prefix) {
                problems.push(ConfigProblem {
                    path: format!("limiter.limit_templates.{prefix}"),
                    message: format!(
                        "the client needs a limit template with the prefix {prefix:?}"
                    ),
                });
            }
        }
        for (name, r) in [
            ("event_poll", &self.retry.event_poll),
            ("entity_fetch", &self.retry.entity_fetch),
            ("backfill", &self.retry.backfill),
            ("sweep", &self.retry.sweep),
        ] {
            let mut problem = |field: &str, message: &str| {
                problems.push(ConfigProblem {
                    path: format!("retry.{name}.{field}"),
                    message: message.to_owned(),
                })
            };
            if r.max_attempts < 1 {
                problem("max_attempts", "must be at least 1");
            }
            if r.base_ms > r.cap_ms {
                problem("base_ms", "must be at most cap_ms");
            }
            if r.lock_base_ms > r.cap_ms {
                problem("lock_base_ms", "must be at most cap_ms");
            }
            if r.attempt_timeout_ms == 0 {
                problem("attempt_timeout_ms", "must be more than 0");
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError { problems })
        }
    }
}

fn problem(problems: &mut Vec<ConfigProblem>, path: &str, message: impl Into<String>) {
    problems.push(ConfigProblem {
        path: path.to_owned(),
        message: message.into(),
    });
}

fn child<'a>(node: &'a NodeConfig, name: &str) -> Option<&'a NodeConfig> {
    node.children.iter().find(|c| c.name == name)
}

fn is_leaf(node: &NodeConfig) -> bool {
    node.children.is_empty() && node.dynamic.is_none()
}

/// A static child that must exist. Reports a problem if it does not.
fn need<'a>(
    node: &'a NodeConfig,
    path: &str,
    name: &str,
    problems: &mut Vec<ConfigProblem>,
) -> Option<(&'a NodeConfig, String)> {
    let child_path = format!("{path}/{name}");
    match child(node, name) {
        Some(c) => Some((c, child_path)),
        None => {
            problem(
                problems,
                &child_path,
                format!("the client needs the static node {name:?} here (design section 4.3)"),
            );
            None
        }
    }
}

fn need_leaf(node: &NodeConfig, path: &str, problems: &mut Vec<ConfigProblem>) {
    if !is_leaf(node) {
        problem(
            problems,
            path,
            "must be a leaf: no children and no template",
        );
    }
}

/// The template of a node, which must be a leaf.
fn need_leaf_template(node: &NodeConfig, path: &str, problems: &mut Vec<ConfigProblem>) {
    match &node.dynamic {
        Some(t) => need_leaf(t, &format!("{path}/*"), problems),
        None => problem(
            problems,
            &format!("{path}.dynamic"),
            "the client needs a template here (design section 4.3)",
        ),
    }
}

/// Checks the shape of design section 4.3.
fn check_shape(root: &NodeConfig, problems: &mut Vec<ConfigProblem>) {
    let base = "limiter.root";
    if let Some((platform, path)) = need(root, base, "platform", problems) {
        check_work(platform, &path, problems);
    }
    if let Some((connect, path)) = need(root, base, "connect", problems) {
        match &connect.dynamic {
            Some(t) => {
                let tpath = format!("{path}/*");
                check_work(t, &tpath, problems);
                if t.backoff.is_none() {
                    problem(
                        problems,
                        &format!("{tpath}.backoff"),
                        "the template of connect needs a backoff, for an account that is not valid",
                    );
                }
            }
            None => problem(
                problems,
                &format!("{path}.dynamic"),
                "connect needs a template for the connected accounts",
            ),
        }
    }
}

/// Checks the work subtree: a leaf `events`, and `bulk` with a leaf `fetch` and the nodes
/// `backfill` and `sweep`, each with a template that is a leaf.
fn check_work(node: &NodeConfig, path: &str, problems: &mut Vec<ConfigProblem>) {
    if let Some((events, p)) = need(node, path, "events", problems) {
        need_leaf(events, &p, problems);
    }
    let Some((bulk, bpath)) = need(node, path, "bulk", problems) else {
        return;
    };
    if let Some((fetch, p)) = need(bulk, &bpath, "fetch", problems) {
        need_leaf(fetch, &p, problems);
    }
    if let Some((backfill, p)) = need(bulk, &bpath, "backfill", problems) {
        need_leaf_template(backfill, &p, problems);
    }
    if let Some((sweep, p)) = need(bulk, &bpath, "sweep", problems) {
        need_leaf_template(sweep, &p, problems);
        if sweep.policy != Policy::Deadline {
            problem(
                problems,
                &format!("{p}.policy"),
                "must be deadline, so that set_sweep_deadline has an effect",
            );
        }
    }
}
