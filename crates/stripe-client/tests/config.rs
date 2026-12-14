//! The configuration and its validation (design sections 4.3, 4.4 and 9).
#![allow(clippy::disallowed_methods, reason = "tests start their own tasks")]

use ductkit_stripe_client::ratelimit::{NodeConfig, Policy};
use ductkit_stripe_client::{ApiVersion, ClientConfig, ConfigError};

const EXAMPLE: &str = include_str!("../config.example.toml");

fn example() -> ClientConfig {
    toml::from_str(EXAMPLE).expect("the example parses")
}

fn problems(config: &ClientConfig) -> Vec<(String, String)> {
    let ConfigError { problems } = config.validate().expect_err("the config is not valid");
    problems.into_iter().map(|p| (p.path, p.message)).collect()
}

/// Asserts that the config is not valid, and that one problem has `path`.
fn rejected_at(config: &ClientConfig, path: &str) {
    let ps = problems(config);
    assert!(
        ps.iter().any(|(p, _)| p == path),
        "no problem at {path}: {ps:?}"
    );
}

fn node_mut<'a>(root: &'a mut NodeConfig, path: &[&str]) -> &'a mut NodeConfig {
    let mut n = root;
    for name in path {
        n = if *name == "*" {
            n.dynamic.as_deref_mut().expect("a template")
        } else {
            n.children
                .iter_mut()
                .find(|c| c.name == *name)
                .unwrap_or_else(|| panic!("no node {name}"))
        };
    }
    n
}

#[test]
fn the_toml_example_parses_and_is_valid() {
    let config = example();
    assert_eq!(config.api_version, ApiVersion::Endive);
    config.validate().unwrap();
    // The share of the connected accounts comes from the weights of the two nodes.
    let root = &config.limiter.root;
    assert_eq!(root.children[0].name, "platform");
    assert_eq!(root.children[0].weight, 80);
    assert_eq!(root.children[1].name, "connect");
    assert_eq!(root.children[1].weight, 20);
    assert_eq!(root.children[1].policy, Policy::Weighted);
}

#[test]
fn a_config_round_trips_through_toml() {
    let config = example();
    let text = toml::to_string(&config).unwrap();
    let back: ClientConfig = toml::from_str(&text).unwrap();
    assert_eq!(back, config);
}

#[test]
fn a_field_cannot_be_left_out_and_an_unknown_field_is_an_error() {
    let without_version = EXAMPLE.replace("api_version = \"2026-11-18.endive\"\n", "");
    assert!(toml::from_str::<ClientConfig>(&without_version).is_err());
    let unknown = format!("extra = 1\n{EXAMPLE}");
    assert!(toml::from_str::<ClientConfig>(&unknown).is_err());
    let bad_version = EXAMPLE.replace("2026-11-18.endive", "2020-01-01.nope");
    assert!(toml::from_str::<ClientConfig>(&bad_version).is_err());
}

#[test]
fn the_limiter_validation_problems_have_the_limiter_prefix() {
    let mut c = example();
    node_mut(&mut c.limiter.root, &["platform"]).weight = 0;
    rejected_at(&c, "limiter.root/platform.weight");
}

#[test]
fn the_root_needs_platform_and_connect() {
    for name in ["platform", "connect"] {
        let mut c = example();
        c.limiter.root.children.retain(|n| n.name != name);
        rejected_at(&c, &format!("limiter.root/{name}"));
    }
}

#[test]
fn another_static_child_of_the_root_is_allowed() {
    let mut c = example();
    let mut other = c.limiter.root.children[0].clone();
    other.name = "other".into();
    c.limiter.root.children.push(other);
    c.validate().unwrap();
}

#[test]
fn the_work_subtree_needs_each_of_its_nodes() {
    let cases: [(&[&str], &str, &str); 5] = [
        (&["platform"], "events", "limiter.root/platform/events"),
        (&["platform"], "bulk", "limiter.root/platform/bulk"),
        (
            &["platform", "bulk"],
            "fetch",
            "limiter.root/platform/bulk/fetch",
        ),
        (
            &["connect", "*", "bulk"],
            "backfill",
            "limiter.root/connect/*/bulk/backfill",
        ),
        (
            &["connect", "*", "bulk"],
            "sweep",
            "limiter.root/connect/*/bulk/sweep",
        ),
    ];
    for (parent, name, path) in cases {
        let mut c = example();
        node_mut(&mut c.limiter.root, parent)
            .children
            .retain(|n| n.name != name);
        rejected_at(&c, path);
    }
}

#[test]
fn events_and_fetch_must_be_leaves() {
    let mut c = example();
    let leaf = node_mut(&mut c.limiter.root, &["platform", "bulk", "fetch"]).clone();
    node_mut(&mut c.limiter.root, &["platform", "events"]).dynamic = Some(Box::new(leaf.clone()));
    let mut child = leaf;
    child.name = "x".into();
    node_mut(&mut c.limiter.root, &["connect", "*", "bulk", "fetch"])
        .children
        .push(child);
    rejected_at(&c, "limiter.root/platform/events");
    rejected_at(&c, "limiter.root/connect/*/bulk/fetch");
}

#[test]
fn backfill_and_sweep_need_a_template_that_is_a_leaf() {
    let mut c = example();
    node_mut(&mut c.limiter.root, &["platform", "bulk", "backfill"]).dynamic = None;
    rejected_at(&c, "limiter.root/platform/bulk/backfill.dynamic");

    let mut c = example();
    let fetch = node_mut(&mut c.limiter.root, &["platform", "bulk", "fetch"]).clone();
    node_mut(&mut c.limiter.root, &["platform", "bulk", "sweep", "*"])
        .children
        .push(NodeConfig {
            name: "x".into(),
            ..fetch
        });
    rejected_at(&c, "limiter.root/platform/bulk/sweep/*");
}

#[test]
fn a_sweep_without_the_policy_deadline_is_rejected() {
    for parent in [
        &["platform", "bulk", "sweep"][..],
        &["connect", "*", "bulk", "sweep"],
    ] {
        let mut c = example();
        node_mut(&mut c.limiter.root, parent).policy = Policy::Weighted;
        let path = format!("limiter.root/{}.policy", parent.join("/"));
        rejected_at(&c, &path);
    }
}

#[test]
fn connect_needs_a_template_with_a_backoff() {
    let mut c = example();
    node_mut(&mut c.limiter.root, &["connect", "*"]).backoff = None;
    rejected_at(&c, "limiter.root/connect/*.backoff");

    let mut c = example();
    node_mut(&mut c.limiter.root, &["connect"]).dynamic = None;
    rejected_at(&c, "limiter.root/connect.dynamic");
}

#[test]
fn the_template_of_connect_needs_the_work_subtree() {
    let mut c = example();
    node_mut(&mut c.limiter.root, &["connect", "*"])
        .children
        .retain(|n| n.name != "events");
    rejected_at(&c, "limiter.root/connect/*/events");
}

#[test]
fn the_account_and_endpoint_templates_are_required() {
    for prefix in ["account:", "endpoint:"] {
        let mut c = example();
        c.limiter.limit_templates.remove(prefix);
        rejected_at(&c, &format!("limiter.limit_templates.{prefix}"));
    }
}

#[test]
fn a_fixed_limit_account_acct_does_not_replace_the_template() {
    let mut c = example();
    let account = c.limiter.limit_templates.remove("account:").unwrap();
    c.limiter.limits.insert("account:acct_".into(), account);
    rejected_at(&c, "limiter.limit_templates.account:");
}

#[test]
fn a_longer_template_and_a_fixed_limit_are_allowed_beside_the_templates() {
    let mut c = example();
    let endpoint = c.limiter.limit_templates["endpoint:"].clone();
    c.limiter
        .limit_templates
        .insert("endpoint:platform:".into(), endpoint.clone());
    c.limiter.limits.insert("account:platform".into(), endpoint);
    c.validate().unwrap();
}

#[test]
fn each_retry_rule_rejects_a_config_with_its_path() {
    let mut c = example();
    c.retry.event_poll.max_attempts = 0;
    c.retry.entity_fetch.base_ms = c.retry.entity_fetch.cap_ms + 1;
    c.retry.backfill.lock_base_ms = c.retry.backfill.cap_ms + 1;
    c.retry.sweep.attempt_timeout_ms = 0;
    let ps = problems(&c);
    let paths: Vec<&str> = ps.iter().map(|(p, _)| p.as_str()).collect();
    for path in [
        "retry.event_poll.max_attempts",
        "retry.entity_fetch.base_ms",
        "retry.backfill.lock_base_ms",
        "retry.sweep.attempt_timeout_ms",
    ] {
        assert!(paths.contains(&path), "{path} not in {paths:?}");
    }
}

#[test]
fn the_error_message_names_each_problem() {
    let mut c = example();
    c.retry.sweep.attempt_timeout_ms = 0;
    let text = c.validate().unwrap_err().to_string();
    assert!(text.contains("retry.sweep.attempt_timeout_ms"), "{text}");
}
