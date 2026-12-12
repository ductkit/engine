//! The configuration types, their serde forms and the validation (design section 9).

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The configuration of a limiter.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimiterConfig {
    pub root: NodeConfig,
    /// Limits by key.
    pub limits: BTreeMap<String, LimitConfig>,
    /// Limits made at run time, by key prefix. The longest matching prefix wins.
    pub limit_templates: BTreeMap<String, LimitConfig>,
    /// Seed of the random numbers for jitter. None: a random seed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

/// A node of the scheduling tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// Empty for the root and for a template.
    pub name: String,
    /// How the node chooses among its children. Default: weighted.
    pub policy: Policy,
    /// Used when the parent's policy is weighted. Default 1, at least 1.
    pub weight: u32,
    /// Limits that each request under this node uses.
    pub limits: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub breaker: Option<BreakerConfig>,
    pub backoff: BackoffConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_budget: Option<RetryBudgetConfig>,
    pub children: Vec<NodeConfig>,
    /// The template for the children that the caller makes at run time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic: Option<Box<NodeConfig>>,
    /// For a dynamic node: the idle time before the limiter removes it. Default 600000.
    pub idle_ttl_ms: u64,
    /// For a `deadline` node: the deadline of a waiting child with no deadline, from the
    /// time when it started to wait. Default 3600000.
    pub default_deadline_ms: u64,
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            name: String::new(),
            policy: Policy::Weighted,
            weight: 1,
            limits: Vec::new(),
            breaker: None,
            backoff: BackoffConfig::default(),
            retry_budget: None,
            children: Vec::new(),
            dynamic: None,
            idle_ttl_ms: 600_000,
            default_deadline_ms: 3_600_000,
        }
    }
}

impl NodeConfig {
    /// A node with this name and the default settings.
    pub fn named(name: impl Into<String>) -> Self {
        NodeConfig {
            name: name.into(),
            ..NodeConfig::default()
        }
    }
}

/// How a node chooses among its ready children (design section 4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Policy {
    /// The first ready child in the order of the configuration.
    Priority,
    /// Stride scheduling with the weights of the children.
    #[default]
    Weighted,
    /// The ready child with the earliest deadline.
    Deadline,
}

/// A limit: a token bucket, a concurrency limit, or both.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LimitConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate: Option<RateConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<ConcurrencyConfig>,
    /// For a limit made from a template: the idle time before the limiter removes it.
    /// Default 600000.
    pub idle_ttl_ms: u64,
}

impl Default for LimitConfig {
    fn default() -> Self {
        LimitConfig {
            rate: None,
            concurrency: None,
            idle_ttl_ms: 600_000,
        }
    }
}

/// A token bucket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateConfig {
    /// Tokens each second. With adapt, this is the ceiling.
    pub rate: f64,
    /// The maximum number of tokens.
    pub burst: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapt: Option<AdaptConfig>,
}

/// A concurrency limit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyConfig {
    /// The maximum number of permits in flight. With adapt, this is the ceiling.
    pub max: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapt: Option<AdaptConfig>,
}

/// The AIMD settings of a rate or a concurrency limit (design sections 5.1 and 5.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdaptConfig {
    /// Factor for a decrease, in (0, 1).
    pub decrease: f64,
    /// Step for an increase.
    pub increase: f64,
    pub increase_interval_ms: u64,
    /// The lowest current value.
    pub min: f64,
}

/// A circuit breaker (design section 7.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BreakerConfig {
    /// The number of recent outcomes that the breaker counts.
    pub window: u32,
    pub min_failures: u32,
    pub failure_ratio: f64,
    pub base_ms: u64,
    pub cap_ms: u64,
    /// Adaptive limits whose current rate goes to `restart_fraction × ceiling` when the
    /// breaker closes. Default: none.
    #[serde(default)]
    pub restart_limits: Vec<String>,
    /// Default 1 (no slow start).
    #[serde(default = "one")]
    pub restart_fraction: f64,
}

fn one() -> f64 {
    1.0
}

/// The backoff of a node (design section 7.2). Default: `base_ms = 1000`, `cap_ms = 300000`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BackoffConfig {
    pub base_ms: u64,
    pub cap_ms: u64,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        BackoffConfig {
            base_ms: 1_000,
            cap_ms: 300_000,
        }
    }
}

/// A retry budget (design section 7.3).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryBudgetConfig {
    /// Added to the budget for each first attempt that is granted through the node.
    pub ratio: f64,
    /// Added to the budget each second.
    pub min_per_second: f64,
    /// The maximum, and the start value, of the budget.
    pub max: f64,
}

/// A configuration that is not valid. It holds each problem and its path.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub struct ConfigError {
    pub problems: Vec<ConfigProblem>,
}

/// One problem of a configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigProblem {
    /// Where the problem is, for example `root/bulk.weight` or `limits.account.rate.burst`.
    pub path: String,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the rate limiter configuration is not valid")?;
        for (i, p) in self.problems.iter().enumerate() {
            write!(
                f,
                "{} {}: {}",
                if i == 0 { ":" } else { ";" },
                p.path,
                p.message
            )?;
        }
        Ok(())
    }
}

impl fmt::Display for ConfigProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.message)
    }
}

impl LimiterConfig {
    /// The limit config for a key: a fixed limit, or else the template with the longest
    /// matching prefix.
    pub fn resolve_limit(&self, key: &str) -> Option<&LimitConfig> {
        if let Some(l) = self.limits.get(key) {
            return Some(l);
        }
        self.limit_templates
            .iter()
            .filter(|(prefix, _)| key.starts_with(prefix.as_str()))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, l)| l)
    }

    /// Checks the configuration (design section 9.3). Returns each problem with its path.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut v = Validator {
            config: self,
            problems: Vec::new(),
        };
        for (key, limit) in &self.limits {
            v.limit(&format!("limits.{key}"), limit);
        }
        for (prefix, limit) in &self.limit_templates {
            v.limit(&format!("limit_templates.{prefix}"), limit);
        }
        v.node("root", &self.root);
        if v.problems.is_empty() {
            Ok(())
        } else {
            Err(ConfigError {
                problems: v.problems,
            })
        }
    }
}

struct Validator<'a> {
    config: &'a LimiterConfig,
    problems: Vec<ConfigProblem>,
}

impl Validator<'_> {
    fn problem(&mut self, path: &str, field: &str, message: impl Into<String>) {
        self.problems.push(ConfigProblem {
            path: format!("{path}.{field}"),
            message: message.into(),
        });
    }

    fn limit(&mut self, path: &str, limit: &LimitConfig) {
        if let Some(r) = &limit.rate {
            let p = format!("{path}.rate");
            if !(r.rate > 0.0 && r.rate.is_finite()) {
                self.problem(&p, "rate", "must be more than 0");
            }
            if !(r.burst >= 1.0 && r.burst.is_finite()) {
                self.problem(&p, "burst", "must be at least 1");
            }
            if let Some(a) = &r.adapt {
                self.adapt(&format!("{p}.adapt"), a, r.rate, false);
            }
        }
        if let Some(c) = &limit.concurrency {
            let p = format!("{path}.concurrency");
            if c.max < 1 {
                self.problem(&p, "max", "must be at least 1");
            }
            if let Some(a) = &c.adapt {
                self.adapt(&format!("{p}.adapt"), a, f64::from(c.max), true);
            }
        }
    }

    fn adapt(&mut self, path: &str, a: &AdaptConfig, ceiling: f64, concurrency: bool) {
        let low = if concurrency { 1.0 } else { f64::MIN_POSITIVE };
        if !(a.min >= low && a.min <= ceiling) {
            let lower = if concurrency {
                "at least 1"
            } else {
                "more than 0"
            };
            self.problem(
                path,
                "min",
                format!("must be {lower} and at most the ceiling"),
            );
        }
        if !(a.increase > 0.0 && a.increase.is_finite()) {
            self.problem(path, "increase", "must be more than 0");
        }
        if a.increase_interval_ms == 0 {
            self.problem(path, "increase_interval_ms", "must be more than 0");
        }
        if !(a.decrease > 0.0 && a.decrease < 1.0) {
            self.problem(path, "decrease", "must be in (0, 1)");
        }
    }

    fn known_limit(&self, key: &str) -> bool {
        self.config.resolve_limit(key).is_some()
    }

    fn node(&mut self, path: &str, node: &NodeConfig) {
        if node.weight < 1 {
            self.problem(path, "weight", "must be at least 1");
        }
        for key in &node.limits {
            if !self.known_limit(key) {
                self.problem(
                    path,
                    "limits",
                    format!("the limit {key:?} does not exist and matches no template"),
                );
            }
        }
        if node.backoff.base_ms > node.backoff.cap_ms {
            self.problem(
                &format!("{path}.backoff"),
                "base_ms",
                "must be at most cap_ms",
            );
        }
        if let Some(b) = &node.breaker {
            let p = format!("{path}.breaker");
            if !(b.failure_ratio > 0.0 && b.failure_ratio <= 1.0) {
                self.problem(&p, "failure_ratio", "must be in (0, 1]");
            }
            if !(b.restart_fraction > 0.0 && b.restart_fraction <= 1.0) {
                self.problem(&p, "restart_fraction", "must be in (0, 1]");
            }
            if b.window < 1 {
                self.problem(&p, "window", "must be at least 1");
            }
            if b.min_failures > b.window {
                self.problem(&p, "min_failures", "must be at most window");
            }
            if b.base_ms > b.cap_ms {
                self.problem(&p, "base_ms", "must be at most cap_ms");
            }
            for key in &b.restart_limits {
                match self.config.resolve_limit(key) {
                    None => self.problem(
                        &p,
                        "restart_limits",
                        format!("the limit {key:?} does not exist and matches no template"),
                    ),
                    Some(l) if l.rate.as_ref().and_then(|r| r.adapt.as_ref()).is_none() => self
                        .problem(
                            &p,
                            "restart_limits",
                            format!("the limit {key:?} has no adaptive rate"),
                        ),
                    Some(_) => {}
                }
            }
        }
        if let Some(r) = &node.retry_budget {
            let p = format!("{path}.retry_budget");
            if !(r.ratio >= 0.0 && r.ratio.is_finite()) {
                self.problem(&p, "ratio", "must be at least 0");
            }
            if !(r.min_per_second >= 0.0 && r.min_per_second.is_finite()) {
                self.problem(&p, "min_per_second", "must be at least 0");
            }
            if !(r.max >= 1.0 && r.max.is_finite()) {
                self.problem(&p, "max", "must be at least 1");
            }
        }
        if node.children.is_empty() && node.dynamic.is_none() && node.policy != Policy::default() {
            self.problem(
                path,
                "policy",
                "a node with no children and no template has no policy",
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for child in &node.children {
            let child_path = format!("{path}/{}", child.name);
            if child.name.is_empty() {
                self.problem(&child_path, "name", "must not be empty");
            } else if child.name.contains('/') {
                self.problem(&child_path, "name", "must not contain '/'");
            } else if !seen.insert(child.name.as_str()) {
                self.problem(&child_path, "name", "is the name of a sibling");
            }
            self.node(&child_path, child);
        }
        if let Some(t) = &node.dynamic {
            self.node(&format!("{path}/*"), t);
        }
    }
}
