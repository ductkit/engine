//! The configuration: the serde form and the validation (design section 9).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

mod common;

use common::{base_config, base_node, no_limit, rate};
use ductkit_ratelimit::{
    AdaptConfig, BackoffConfig, BreakerConfig, ConcurrencyConfig, LimitConfig, LimiterConfig,
    NodeConfig, Policy, RateConfig, RetryBudgetConfig,
};

const EXAMPLE: &str = r#"
seed = 7

[limits.account]
rate = { rate = 50.0, burst = 10.0, adapt = { decrease = 0.5, increase = 1.0, increase_interval_ms = 1000, min = 1.0 } }
concurrency = { max = 20, adapt = { decrease = 0.5, increase = 1.0, increase_interval_ms = 1000, min = 2.0 } }
idle_ttl_ms = 600000

[limit_templates."endpoint:"]
rate = { rate = 20.0, burst = 5.0, adapt = { decrease = 0.5, increase = 0.5, increase_interval_ms = 1000, min = 0.5 } }
idle_ttl_ms = 600000

[root]
name = ""
policy = "weighted"
weight = 1
limits = ["account"]
breaker = { window = 20, min_failures = 5, failure_ratio = 0.5, base_ms = 1000, cap_ms = 300000, restart_limits = ["account"], restart_fraction = 0.1 }
retry_budget = { ratio = 0.1, min_per_second = 1.0, max = 50.0 }
idle_ttl_ms = 600000
default_deadline_ms = 3600000

[[root.children]]
name = "events"
policy = "weighted"
weight = 90
limits = []
children = []
idle_ttl_ms = 600000
default_deadline_ms = 3600000

[[root.children]]
name = "bulk"
policy = "weighted"
weight = 10
limits = []
idle_ttl_ms = 600000
default_deadline_ms = 3600000

  [[root.children.children]]
  name = "fetch"
  policy = "weighted"
  weight = 6
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

  [[root.children.children]]
  name = "backfill"
  policy = "weighted"
  weight = 3
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

    [root.children.children.dynamic]
    name = ""
    policy = "weighted"
    weight = 1
    limits = []
    children = []
    backoff = { base_ms = 60000, cap_ms = 3600000 }
    idle_ttl_ms = 600000
    default_deadline_ms = 3600000

  [[root.children.children]]
  name = "sweep"
  policy = "deadline"
  weight = 1
  limits = []
  children = []
  idle_ttl_ms = 600000
  default_deadline_ms = 3600000

    [root.children.children.dynamic]
    name = ""
    policy = "weighted"
    weight = 1
    limits = []
    children = []
    backoff = { base_ms = 60000, cap_ms = 3600000 }
    idle_ttl_ms = 600000
    default_deadline_ms = 3600000
"#;

fn example() -> LimiterConfig {
    toml::from_str(EXAMPLE).expect("the example of the design parses")
}

fn adapt() -> AdaptConfig {
    AdaptConfig {
        decrease: 0.5,
        increase: 1.0,
        increase_interval_ms: 1000,
        min: 1.0,
    }
}

/// The paths of the problems of a configuration that is not valid.
fn problems(config: &LimiterConfig) -> Vec<String> {
    let err = config
        .validate()
        .expect_err("the configuration is not valid");
    err.problems.iter().map(|p| p.path.clone()).collect()
}

fn assert_problem(config: &LimiterConfig, path: &str) {
    let paths = problems(config);
    assert!(
        paths.iter().any(|p| p == path),
        "expected a problem at {path}, got {paths:?}"
    );
}

fn simple() -> LimiterConfig {
    let mut c = base_config();
    c.limits.insert("account".into(), rate(10.0, 5.0));
    c.root.limits = vec!["account".into()];
    c.root.children = vec![base_node("a"), base_node("b")];
    c
}

#[test]
fn the_example_of_the_design_is_valid() {
    let c = example();
    c.validate().expect("valid");
    assert_eq!(c.seed, Some(7));
    assert_eq!(c.root.policy, Policy::Weighted);
    assert_eq!(c.root.children.len(), 2);
    let bulk = &c.root.children[1];
    assert_eq!(bulk.weight, 10);
    assert_eq!(bulk.children[2].policy, Policy::Deadline);
    let sweep_template = bulk.children[2].dynamic.as_ref().unwrap();
    assert_eq!(sweep_template.backoff.as_ref().unwrap().base_ms, 60000);
    assert_eq!(c.root.children[0].backoff, None);
    assert_eq!(c.limits["account"].idle_ttl_ms, 600_000);
}

#[test]
fn the_serialized_form_round_trips() {
    let c = example();
    let text = toml::to_string(&c).expect("serializes");
    let back: LimiterConfig = toml::from_str(&text).expect("parses");
    assert_eq!(back, c);
}

#[test]
fn an_unknown_field_is_rejected() {
    let r: Result<LimiterConfig, _> = toml::from_str("[root]\nwieght = 3\n");
    assert!(r.is_err());
}

#[test]
fn the_longest_matching_template_wins() {
    let mut c = base_config();
    c.limit_templates.insert("endpoint:".into(), rate(1.0, 1.0));
    c.limit_templates
        .insert("endpoint:/v1/".into(), rate(2.0, 1.0));
    assert_eq!(
        c.resolve_limit("endpoint:/v1/x")
            .unwrap()
            .rate
            .as_ref()
            .unwrap()
            .rate,
        2.0
    );
    assert_eq!(
        c.resolve_limit("endpoint:/v2/x")
            .unwrap()
            .rate
            .as_ref()
            .unwrap()
            .rate,
        1.0
    );
    assert!(c.resolve_limit("other").is_none());
}

#[test]
fn sibling_names_are_unique_not_empty_and_have_no_slash() {
    let mut c = simple();
    c.root.children[1].name = "a".into();
    assert_problem(&c, "root/a.name");

    let mut c = simple();
    c.root.children[1].name = String::new();
    assert_problem(&c, "root/.name");

    let mut c = simple();
    c.root.children[1].name = "x/y".into();
    assert_problem(&c, "root/x/y.name");
}

#[test]
fn a_weight_is_at_least_one() {
    let mut c = simple();
    c.root.children[0].weight = 0;
    assert_problem(&c, "root/a.weight");
}

#[test]
fn rates_bursts_and_maxima_are_checked() {
    let mut c = simple();
    c.limits.insert("x".into(), rate(0.0, 1.0));
    assert_problem(&c, "limits.x.rate.rate");

    let mut c = simple();
    c.limits.insert("x".into(), rate(1.0, 0.5));
    assert_problem(&c, "limits.x.rate.burst");

    let mut c = simple();
    c.limits.insert(
        "x".into(),
        LimitConfig {
            concurrency: Some(ConcurrencyConfig {
                max: 0,
                adapt: None,
            }),
            ..no_limit()
        },
    );
    assert_problem(&c, "limits.x.concurrency.max");

    let mut c = simple();
    c.limit_templates.insert("t:".into(), rate(f64::NAN, 1.0));
    assert_problem(&c, "limit_templates.t:.rate.rate");
}

#[test]
fn adapt_settings_are_checked() {
    let with = |a: AdaptConfig| {
        let mut c = simple();
        c.limits.insert(
            "x".into(),
            LimitConfig {
                rate: Some(RateConfig {
                    rate: 10.0,
                    burst: 1.0,
                    adapt: Some(a),
                }),
                ..no_limit()
            },
        );
        c
    };
    assert_problem(
        &with(AdaptConfig {
            min: 0.0,
            ..adapt()
        }),
        "limits.x.rate.adapt.min",
    );
    assert_problem(
        &with(AdaptConfig {
            min: 11.0,
            ..adapt()
        }),
        "limits.x.rate.adapt.min",
    );
    assert_problem(
        &with(AdaptConfig {
            increase: 0.0,
            ..adapt()
        }),
        "limits.x.rate.adapt.increase",
    );
    assert_problem(
        &with(AdaptConfig {
            increase_interval_ms: 0,
            ..adapt()
        }),
        "limits.x.rate.adapt.increase_interval_ms",
    );
    assert_problem(
        &with(AdaptConfig {
            decrease: 1.0,
            ..adapt()
        }),
        "limits.x.rate.adapt.decrease",
    );
    assert_problem(
        &with(AdaptConfig {
            decrease: 0.0,
            ..adapt()
        }),
        "limits.x.rate.adapt.decrease",
    );

    let mut c = simple();
    c.limits.insert(
        "x".into(),
        LimitConfig {
            concurrency: Some(ConcurrencyConfig {
                max: 10,
                adapt: Some(AdaptConfig {
                    min: 0.5,
                    ..adapt()
                }),
            }),
            ..no_limit()
        },
    );
    assert_problem(&c, "limits.x.concurrency.adapt.min");
}

fn breaker() -> BreakerConfig {
    BreakerConfig {
        window: 10,
        min_failures: 3,
        failure_ratio: 0.5,
        base_ms: 100,
        cap_ms: 1000,
        restart_limits: vec![],
        restart_fraction: 0.5,
    }
}

#[test]
fn breaker_settings_are_checked() {
    let with = |b: BreakerConfig| {
        let mut c = simple();
        c.root.children[0].breaker = Some(b);
        c
    };
    assert_problem(
        &with(BreakerConfig {
            failure_ratio: 0.0,
            ..breaker()
        }),
        "root/a.breaker.failure_ratio",
    );
    assert_problem(
        &with(BreakerConfig {
            failure_ratio: 1.5,
            ..breaker()
        }),
        "root/a.breaker.failure_ratio",
    );
    assert_problem(
        &with(BreakerConfig {
            restart_fraction: 0.0,
            ..breaker()
        }),
        "root/a.breaker.restart_fraction",
    );
    assert_problem(
        &with(BreakerConfig {
            min_failures: 11,
            ..breaker()
        }),
        "root/a.breaker.min_failures",
    );
    assert_problem(
        &with(BreakerConfig {
            base_ms: 2000,
            ..breaker()
        }),
        "root/a.breaker.base_ms",
    );
    with(BreakerConfig {
        failure_ratio: 1.0,
        restart_fraction: 1.0,
        ..breaker()
    })
    .validate()
    .expect("1 is allowed");
}

#[test]
fn a_backoff_base_is_at_most_its_cap() {
    let mut c = simple();
    c.root.children[0].backoff = Some(BackoffConfig {
        base_ms: 10_000,
        cap_ms: 1_000,
    });
    assert_problem(&c, "root/a.backoff.base_ms");
}

#[test]
fn retry_budget_settings_are_checked() {
    let mut c = simple();
    c.root.retry_budget = Some(RetryBudgetConfig {
        ratio: -1.0,
        min_per_second: -1.0,
        max: 0.0,
    });
    let paths = problems(&c);
    for p in [
        "root.retry_budget.ratio",
        "root.retry_budget.min_per_second",
        "root.retry_budget.max",
    ] {
        assert!(paths.iter().any(|x| x == p), "{p} in {paths:?}");
    }
}

#[test]
fn each_named_limit_exists_or_matches_a_template() {
    let mut c = simple();
    c.root.children[0].limits = vec!["nope".into()];
    assert_problem(&c, "root/a.limits");

    let mut c = simple();
    c.limit_templates.insert("endpoint:".into(), rate(1.0, 1.0));
    c.root.children[0].limits = vec!["endpoint:/v1/x".into()];
    c.validate().expect("a template matches");

    let mut c = simple();
    c.root.children[0].breaker = Some(BreakerConfig {
        restart_limits: vec!["nope".into()],
        ..breaker()
    });
    assert_problem(&c, "root/a.breaker.restart_limits");
}

#[test]
fn a_restart_limit_has_an_adaptive_rate() {
    let mut c = simple();
    c.root.breaker = Some(BreakerConfig {
        restart_limits: vec!["account".into()],
        ..breaker()
    });
    assert_problem(&c, "root.breaker.restart_limits");

    c.limits
        .get_mut("account")
        .unwrap()
        .rate
        .as_mut()
        .unwrap()
        .adapt = Some(adapt());
    c.validate().expect("the limit is adaptive");
}

/// The fields of type `Option`. Each other field is required.
const OPTIONAL: [&str; 8] = [
    "seed",
    "breaker",
    "backoff",
    "retry_budget",
    "dynamic",
    "rate",
    "concurrency",
    "adapt",
];

/// The path of each field in a parsed configuration, as a list of table keys and array
/// indexes. The keys of the maps `limits` and `limit_templates` are not fields, so only their
/// values are walked.
fn field_paths(value: &toml::Value, path: &mut Vec<String>, map: bool, out: &mut Vec<Vec<String>>) {
    match value {
        toml::Value::Table(t) => {
            for (k, v) in t {
                path.push(k.clone());
                if !map {
                    out.push(path.clone());
                }
                let is_map = !map && path.len() == 1 && (k == "limits" || k == "limit_templates");
                field_paths(v, path, is_map, out);
                path.pop();
            }
        }
        toml::Value::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                path.push(i.to_string());
                field_paths(v, path, false, out);
                path.pop();
            }
        }
        _ => {}
    }
}

fn remove_field(value: &mut toml::Value, path: &[String]) {
    let (last, parents) = path.split_last().unwrap();
    let mut v = value;
    for p in parents {
        v = match v {
            toml::Value::Table(t) => t.get_mut(p).unwrap(),
            toml::Value::Array(a) => &mut a[p.parse::<usize>().unwrap()],
            _ => unreachable!(),
        };
    }
    v.as_table_mut().unwrap().remove(last).unwrap();
}

#[test]
fn each_field_except_the_options_is_required() {
    // Remove one field at a time from the example. A missing `Option` field parses; each
    // other missing field makes the parse fail.
    let full: toml::Value = toml::from_str(EXAMPLE).unwrap();
    let mut paths = Vec::new();
    field_paths(&full, &mut Vec::new(), false, &mut paths);
    let names: Vec<&str> = paths.iter().map(|p| p.last().unwrap().as_str()).collect();
    for field in [
        "name",
        "policy",
        "weight",
        "limits",
        "children",
        "idle_ttl_ms",
        "default_deadline_ms",
        "root",
        "limit_templates",
        "restart_limits",
        "restart_fraction",
        "base_ms",
        "cap_ms",
    ]
    .into_iter()
    .chain(OPTIONAL)
    {
        assert!(names.contains(&field), "the example has no {field}");
    }
    for path in &paths {
        let mut v = full.clone();
        remove_field(&mut v, path);
        let parsed = v.try_into::<LimiterConfig>();
        let field = path.last().unwrap().as_str();
        // `rate` is also the name of a required field inside `rate = { … }`.
        let rate_in_rate = field == "rate" && path.len() >= 2 && path[path.len() - 2] == "rate";
        if OPTIONAL.contains(&field) && !rate_in_rate {
            parsed.unwrap_or_else(|e| panic!("without {path:?}: {e}"));
        } else {
            assert!(parsed.is_err(), "without {path:?}");
        }
    }
}

#[test]
fn the_root_and_the_templates_have_no_name() {
    let mut c = simple();
    c.root.name = "x".into();
    assert_problem(&c, "root.name");

    let mut c = simple();
    c.root.children[0].dynamic = Some(Box::new(base_node("t")));
    assert_problem(&c, "root/a/*.name");
}

#[test]
fn a_limit_has_a_rate_or_a_concurrency_limit() {
    let mut c = simple();
    c.limits.insert("x".into(), no_limit());
    assert_problem(&c, "limits.x");

    let mut c = simple();
    c.limit_templates.insert("t:".into(), no_limit());
    assert_problem(&c, "limit_templates.t:");
}

#[test]
fn more_value_checks() {
    let mut c = simple();
    c.root.breaker = Some(BreakerConfig {
        window: 10,
        min_failures: 3,
        failure_ratio: 0.5,
        base_ms: 100,
        cap_ms: 1000,
        restart_limits: vec![],
        restart_fraction: 1.5,
    });
    assert_problem(&c, "root.breaker.restart_fraction");

    let mut c = simple();
    c.limits.insert(
        "x".into(),
        LimitConfig {
            concurrency: Some(ConcurrencyConfig {
                max: 4,
                adapt: Some(AdaptConfig {
                    min: 5.0,
                    ..adapt()
                }),
            }),
            ..no_limit()
        },
    );
    assert_problem(&c, "limits.x.concurrency.adapt.min");

    for burst in [f64::NAN, f64::INFINITY] {
        let mut c = simple();
        c.limits.insert("x".into(), rate(1.0, burst));
        assert_problem(&c, "limits.x.rate.burst");
    }
}

#[test]
fn templates_are_checked_too() {
    let mut c = simple();
    c.root.children[0].dynamic = Some(Box::new(NodeConfig {
        weight: 0,
        ..base_node("")
    }));
    assert_problem(&c, "root/a/*.weight");
}

#[test]
fn all_problems_are_reported() {
    let mut c = simple();
    c.root.children[0].weight = 0;
    c.root.children[1].weight = 0;
    assert_eq!(problems(&c).len(), 2);
    let text = c.validate().unwrap_err().to_string();
    assert!(text.contains("root/a.weight"), "{text}");
}
