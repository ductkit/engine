//! Settings: the user's configuration for one sync pipeline.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ids::{AccountId, EntityType};
use crate::mapping::{self, Mapping, MappingProblem};
use crate::registry::{self, List};

mod duration;

/// A reference to a secret held by the secrets store; never the secret itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SecretRef(pub String);

/// An opaque version label of a stored settings document.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SettingsVersion(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub stripe: StripeSettings,
    #[serde(default)]
    pub connect: ConnectSettings,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub schedule: Schedule,
    #[serde(default)]
    pub lease: LeaseSettings,
    #[serde(default)]
    pub thresholds: Thresholds,
    #[serde(default)]
    pub webhooks: WebhookSettings,
    pub mappings: BTreeMap<EntityType, Mapping>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StripeSettings {
    pub key: SecretRef,
    #[serde(default)]
    pub expected_account: Option<AccountId>,
    #[serde(default)]
    pub sources: Sources,
}

/// Which change sources are on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Sources {
    pub webhooks: bool,
    pub poll_v1: bool,
    pub poll_v2: bool,
}

impl Default for Sources {
    fn default() -> Self {
        Self {
            webhooks: true,
            poll_v1: true,
            poll_v2: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ConnectSettings {
    pub enabled: bool,
    pub poll_events: bool,
    pub poll_share: f64,
}

impl Default for ConnectSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            poll_events: true,
            poll_share: 0.5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    pub api_rps: f64,
    pub events_rps: f64,
    pub backfill_reserved_share: f64,
    pub worker_concurrency: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            api_rps: 25.0,
            events_rps: 5.0,
            backfill_reserved_share: 0.2,
            worker_concurrency: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Schedule {
    #[serde(with = "duration")]
    pub poll_interval: Duration,
    #[serde(with = "duration")]
    pub settle_age: Duration,
    #[serde(with = "duration::option")]
    pub sweep_interval: Option<Duration>,
    #[serde(with = "duration")]
    pub refetch_wait: Duration,
    #[serde(with = "duration::option")]
    pub confirm_refetch_after: Option<Duration>,
    #[serde(with = "duration")]
    pub delete_recheck_after: Duration,
    /// Removes a row once it has been deleted for this long; `None` (the default) keeps
    /// every deleted row. At least `REMOVE_DELETED_ROWS_MIN`.
    #[serde(with = "duration::option")]
    pub remove_deleted_rows_after: Option<Duration>,
}

/// The shortest `schedule.remove_deleted_rows_after`.
pub const REMOVE_DELETED_ROWS_MIN: Duration = Duration::from_secs(3600);

impl Default for Schedule {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_secs(5),
            settle_age: Duration::from_secs(10),
            sweep_interval: Some(Duration::from_secs(24 * 3600)),
            refetch_wait: Duration::from_secs(2),
            confirm_refetch_after: None,
            delete_recheck_after: Duration::from_secs(60),
            remove_deleted_rows_after: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LeaseSettings {
    #[serde(with = "duration")]
    pub duration: Duration,
    #[serde(with = "duration")]
    pub margin: Duration,
}

impl Default for LeaseSettings {
    fn default() -> Self {
        Self {
            duration: Duration::from_secs(30),
            margin: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Thresholds {
    #[serde(with = "duration")]
    pub offline_backfill_after: Duration,
    #[serde(with = "duration")]
    pub receiver_silence_backfill_after: Duration,
    pub max_entity_attempts: u32,
    /// A task whose step has failed continuously for this long halts (its type or the
    /// pipeline) at its next failure. Zero halts on the first counted failure.
    #[serde(with = "duration")]
    pub halt_failing_task_after: Duration,
    pub halt_pipeline_on_type_error: bool,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            offline_backfill_after: Duration::from_secs(7 * 24 * 3600),
            receiver_silence_backfill_after: Duration::from_secs(60 * 3600),
            max_entity_attempts: 10,
            halt_failing_task_after: Duration::from_secs(600),
            halt_pipeline_on_type_error: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WebhookSettings {
    pub signing_secrets: Vec<SecretRef>,
    #[serde(with = "duration")]
    pub tolerance: Duration,
}

impl Default for WebhookSettings {
    fn default() -> Self {
        Self {
            signing_secrets: Vec::new(),
            tolerance: Duration::from_secs(300),
        }
    }
}

/// One thing wrong with a settings document. `Serialize` only: `field` and `reason` are
/// `&'static str`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum SettingsProblem {
    /// `field` is the dotted settings path, e.g. `limits.api_rps`.
    OutOfRange {
        field: &'static str,
        reason: &'static str,
    },
    NoChangeSource,
    Mapping {
        kind: EntityType,
        problem: MappingProblem,
    },
    MissingParentMapping {
        kind: EntityType,
        parent: EntityType,
    },
    DuplicateTable {
        table: String,
    },
    /// A secret reference at `field` (dotted path) looks like a secret value itself.
    SecretRefLooksLikeSecret {
        field: &'static str,
    },
}

/// Something valid in a settings document that the user should know about.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsWarning {
    /// `schedule.remove_deleted_rows_after` is set: a deleted row stays visible, marked
    /// as deleted, until it has been deleted for `after`.
    DeletedRowsStayVisible { after: Duration },
    /// `schedule.remove_deleted_rows_after` is shorter than `schedule.sweep_interval`: a
    /// row marked deleted by mistake can be removed before a sweep has looked at it again
    /// and restored it.
    RemovalBeforeNextSweep {
        after: Duration,
        sweep_interval: Duration,
    },
}

impl fmt::Display for SettingsWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingsWarning::DeletedRowsStayVisible { after } => write!(
                f,
                "schedule.remove_deleted_rows_after is set: a deleted row is removed only \
                 once it has been deleted for {}. Until then it stays in the table, marked \
                 as deleted. Keep filtering on the deleted_at column in every query.",
                duration::format(after)
            ),
            SettingsWarning::RemovalBeforeNextSweep {
                after,
                sweep_interval,
            } => write!(
                f,
                "schedule.remove_deleted_rows_after ({}) is shorter than \
                 schedule.sweep_interval ({}): a row marked deleted by mistake can be \
                 removed before the next sweep has checked it again. Set the period to at \
                 least the sweep interval.",
                duration::format(after),
                duration::format(sweep_interval)
            ),
        }
    }
}

/// Prefixes of Stripe secret values: a reference starting with one is a pasted secret.
const SECRET_PREFIXES: [&str; 3] = ["sk_", "rk_", "whsec_"];

fn looks_like_secret(r: &SecretRef) -> bool {
    SECRET_PREFIXES.iter().any(|p| r.0.starts_with(p))
}

impl Settings {
    /// Checks the settings; an empty result means they are valid.
    pub fn validate(&self) -> Vec<SettingsProblem> {
        let mut problems = Vec::new();
        let mut out_of_range = |field, reason| {
            problems.push(SettingsProblem::OutOfRange { field, reason });
        };

        // Written so that NaN is rejected too.
        if self.limits.api_rps.is_nan() || self.limits.api_rps <= 0.0 {
            out_of_range("limits.api_rps", "must be greater than 0");
        }
        if self.limits.events_rps.is_nan() || self.limits.events_rps <= 0.0 {
            out_of_range("limits.events_rps", "must be greater than 0");
        }
        if self.limits.worker_concurrency < 1 {
            out_of_range("limits.worker_concurrency", "must be at least 1");
        }
        if !(0.0..=1.0).contains(&self.limits.backfill_reserved_share) {
            out_of_range("limits.backfill_reserved_share", "must be between 0 and 1");
        }
        if !(0.0..=1.0).contains(&self.connect.poll_share) {
            out_of_range("connect.poll_share", "must be between 0 and 1");
        }
        if self.lease.margin.is_zero() {
            out_of_range("lease.margin", "must be greater than 0");
        } else if self
            .lease
            .margin
            .checked_mul(2)
            .is_none_or(|twice| twice >= self.lease.duration)
        {
            out_of_range(
                "lease.margin",
                "twice the margin must be less than the lease duration",
            );
        }
        if self.schedule.poll_interval.is_zero() {
            out_of_range("schedule.poll_interval", "must be greater than 0");
        }
        if self.schedule.sweep_interval.is_some_and(|d| d.is_zero()) {
            out_of_range("schedule.sweep_interval", "must be greater than 0 when set");
        }
        if self
            .schedule
            .remove_deleted_rows_after
            .is_some_and(|d| d < REMOVE_DELETED_ROWS_MIN)
        {
            out_of_range(
                "schedule.remove_deleted_rows_after",
                "must be at least 1h when set",
            );
        }
        if self.webhooks.tolerance.is_zero() {
            out_of_range("webhooks.tolerance", "must be greater than 0");
        }
        if self.thresholds.max_entity_attempts == 0 {
            out_of_range("thresholds.max_entity_attempts", "must be at least 1");
        }
        let sources = &self.stripe.sources;
        if !(sources.webhooks || sources.poll_v1 || sources.poll_v2) {
            problems.push(SettingsProblem::NoChangeSource);
        }
        if sources.webhooks && self.webhooks.signing_secrets.is_empty() {
            problems.push(SettingsProblem::OutOfRange {
                field: "webhooks.signing_secrets",
                reason: "at least one signing secret is required when webhooks are on",
            });
        }
        if looks_like_secret(&self.stripe.key) {
            problems.push(SettingsProblem::SecretRefLooksLikeSecret {
                field: "stripe.key",
            });
        }
        if self.webhooks.signing_secrets.iter().any(looks_like_secret) {
            problems.push(SettingsProblem::SecretRefLooksLikeSecret {
                field: "webhooks.signing_secrets",
            });
        }

        let mut tables = HashSet::new();
        let mut reported = HashSet::new();
        for (&kind, mapping) in &self.mappings {
            for problem in mapping::validate(kind, mapping) {
                problems.push(SettingsProblem::Mapping { kind, problem });
            }
            if let List::OfParent { parent, .. } = registry::info(kind).list
                && !self.mappings.contains_key(&parent)
            {
                problems.push(SettingsProblem::MissingParentMapping { kind, parent });
            }
            if !tables.insert(mapping.table.as_str()) && reported.insert(mapping.table.as_str()) {
                problems.push(SettingsProblem::DuplicateTable {
                    table: mapping.table.clone(),
                });
            }
        }
        problems
    }

    /// What the user should know about these settings; empty when nothing.
    pub fn warnings(&self) -> Vec<SettingsWarning> {
        let mut warnings = Vec::new();
        let Some(after) = self.schedule.remove_deleted_rows_after else {
            return warnings;
        };
        warnings.push(SettingsWarning::DeletedRowsStayVisible { after });
        if let Some(sweep_interval) = self.schedule.sweep_interval
            && after < sweep_interval
        {
            warnings.push(SettingsWarning::RemovalBeforeNextSweep {
                after,
                sweep_interval,
            });
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::ApiVersion;
    use serde_json::{Value, json};

    fn mapping_json(table: &str, columns: Value) -> Value {
        json!({
            "table": table,
            "api_version": "2026-11-18.endive",
            "columns": columns,
            "account_column": "account",
            "id_column": "id",
            "fetched_at_column": "fetched_at",
            "changed_at_column": null,
            "generation_column": "generation",
            "snapshot_column": "snapshot",
            "deleted_at_column": "deleted_at",
            "delete_confirmed_column": "delete_confirmed",
        })
    }

    fn customer_mapping_json() -> Value {
        mapping_json(
            "customers",
            json!([
                { "path": "email", "column": "email", "type": "text" },
                { "path": "created", "column": "created", "type": "timestamp" },
            ]),
        )
    }

    fn line_item_mapping(table: &str) -> Mapping {
        serde_json::from_value(mapping_json(
            table,
            json!([{ "path": "description", "column": "description", "type": "text" }]),
        ))
        .unwrap()
    }

    fn invoice_mapping(table: &str) -> Mapping {
        serde_json::from_value(mapping_json(
            table,
            json!([{ "path": "currency", "column": "currency", "type": "text" }]),
        ))
        .unwrap()
    }

    fn minimal() -> Settings {
        serde_json::from_value(json!({
            "stripe": { "key": "env:STRIPE_KEY", "sources": { "webhooks": false, "poll_v1": true, "poll_v2": false } },
            "mappings": { "customer": customer_mapping_json() } }))
        .unwrap()
    }

    #[test]
    fn defaults_are_the_documented_ones() {
        let s = minimal();
        assert_eq!(s.limits.api_rps, 25.0);
        assert_eq!(s.schedule.settle_age, Duration::from_secs(10));
        assert_eq!(s.schedule.sweep_interval, Some(Duration::from_secs(86_400)));
        assert_eq!(s.schedule.confirm_refetch_after, None);
        assert_eq!(
            s.thresholds.receiver_silence_backfill_after,
            Duration::from_secs(60 * 3600)
        );
        assert!(!s.connect.enabled && s.connect.poll_events);
        assert!(s.validate().is_empty());
    }

    #[test]
    fn durations_parse_units_and_reject_garbage() {
        let s: Schedule = serde_json::from_value(
            json!({ "poll_interval": "250ms", "settle_age": "2m", "sweep_interval": null }),
        )
        .unwrap();
        assert_eq!(s.poll_interval, Duration::from_millis(250));
        assert_eq!(s.settle_age, Duration::from_secs(120));
        assert_eq!(s.sweep_interval, None);
        assert!(
            serde_json::from_value::<Schedule>(json!({ "poll_interval": "5 minutes" })).is_err()
        );
        assert!(serde_json::from_value::<Schedule>(json!({ "poll_interval": 5 })).is_err());
    }

    #[test]
    fn durations_round_trip() {
        let s = Settings {
            schedule: Schedule {
                poll_interval: Duration::from_millis(1500),
                ..Schedule::default()
            },
            ..minimal()
        };
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let ok = json!({ "stripe": { "key": "k" }, "mappings": {} });
        assert!(serde_json::from_value::<Settings>(ok.clone()).is_ok()); // `sources` defaults too
        let mut bad = ok;
        bad["bogus"] = json!(1);
        assert!(serde_json::from_value::<Settings>(bad).is_err());
    }

    #[test]
    fn validation_reports_each_problem() {
        let mut s = minimal();
        s.lease.margin = Duration::from_secs(20); // margin * 2 >= duration
        s.connect.poll_share = 1.5;
        s.stripe.sources = Sources {
            webhooks: false,
            poll_v1: false,
            poll_v2: false,
        };
        let p = s.validate();
        assert!(p.iter().any(|x| matches!(
            x,
            SettingsProblem::OutOfRange {
                field: "lease.margin",
                ..
            }
        )));
        assert!(p.iter().any(|x| matches!(
            x,
            SettingsProblem::OutOfRange {
                field: "connect.poll_share",
                ..
            }
        )));
        assert!(p.contains(&SettingsProblem::NoChangeSource));
    }

    fn out_of_range(s: &Settings, field: &str) -> bool {
        s.validate()
            .iter()
            .any(|p| matches!(p, SettingsProblem::OutOfRange { field: f, .. } if *f == field))
    }

    #[test]
    fn zero_intervals_and_attempts_are_rejected() {
        let mut s = minimal();
        s.schedule.poll_interval = Duration::ZERO;
        assert!(out_of_range(&s, "schedule.poll_interval"));

        let mut s = minimal();
        s.schedule.sweep_interval = Some(Duration::ZERO);
        assert!(out_of_range(&s, "schedule.sweep_interval"));
        s.schedule.sweep_interval = None;
        assert!(s.validate().is_empty(), "no sweep at all is fine");

        let mut s = minimal();
        s.webhooks.tolerance = Duration::ZERO;
        assert!(out_of_range(&s, "webhooks.tolerance"));

        let mut s = minimal();
        s.thresholds.max_entity_attempts = 0;
        assert!(out_of_range(&s, "thresholds.max_entity_attempts"));
    }

    #[test]
    fn removing_deleted_rows_is_off_by_default_and_warns_when_on() {
        let mut s = minimal();
        assert_eq!(s.schedule.remove_deleted_rows_after, None);
        assert!(s.warnings().is_empty());
        s.schedule.remove_deleted_rows_after = Some(Duration::from_secs(30 * 24 * 3600));
        assert!(s.validate().is_empty());
        assert_eq!(
            s.warnings(),
            vec![SettingsWarning::DeletedRowsStayVisible {
                after: Duration::from_secs(30 * 24 * 3600)
            }]
        );
        let text = s.warnings()[0].to_string();
        assert!(
            text.contains("Keep filtering on the deleted_at column"),
            "{text}"
        );
        assert_eq!(
            text,
            "schedule.remove_deleted_rows_after is set: a deleted row is removed only once \
             it has been deleted for 30d. Until then it stays in the table, marked as \
             deleted. Keep filtering on the deleted_at column in every query."
        );
    }

    #[test]
    fn a_removal_period_shorter_than_the_sweep_interval_warns() {
        let hour = Duration::from_secs(3600);
        let mut s = minimal();
        s.schedule.remove_deleted_rows_after = Some(hour);
        assert_eq!(s.schedule.sweep_interval, Some(24 * hour), "the default");
        assert_eq!(
            s.warnings(),
            vec![
                SettingsWarning::DeletedRowsStayVisible { after: hour },
                SettingsWarning::RemovalBeforeNextSweep {
                    after: hour,
                    sweep_interval: 24 * hour,
                },
            ]
        );
        assert_eq!(
            s.warnings()[1].to_string(),
            "schedule.remove_deleted_rows_after (1h) is shorter than schedule.sweep_interval \
             (1d): a row marked deleted by mistake can be removed before the next sweep has \
             checked it again. Set the period to at least the sweep interval."
        );

        // Not when the period is at least the interval, nor without sweeps.
        s.schedule.remove_deleted_rows_after = Some(24 * hour);
        assert_eq!(s.warnings().len(), 1);
        s.schedule.remove_deleted_rows_after = Some(hour);
        s.schedule.sweep_interval = None;
        assert_eq!(
            s.warnings(),
            vec![SettingsWarning::DeletedRowsStayVisible { after: hour }]
        );
    }

    #[test]
    fn a_removal_period_under_an_hour_is_out_of_range() {
        let mut s = minimal();
        s.schedule.remove_deleted_rows_after = Some(Duration::from_secs(3599));
        assert!(out_of_range(&s, "schedule.remove_deleted_rows_after"));
        s.schedule.remove_deleted_rows_after = Some(REMOVE_DELETED_ROWS_MIN);
        assert!(s.validate().is_empty(), "an hour is enough");
    }

    #[test]
    fn the_removal_period_parses_and_round_trips() {
        let s: Schedule =
            serde_json::from_value(json!({ "remove_deleted_rows_after": "90d" })).unwrap();
        assert_eq!(
            s.remove_deleted_rows_after,
            Some(Duration::from_secs(90 * 86_400))
        );
        let back: Schedule = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn a_margin_whose_double_overflows_is_out_of_range() {
        let mut s = minimal();
        s.lease.margin = Duration::MAX;
        assert_eq!(
            s.validate(),
            vec![SettingsProblem::OutOfRange {
                field: "lease.margin",
                reason: "twice the margin must be less than the lease duration",
            }]
        );
    }

    #[test]
    fn a_secret_pasted_as_a_reference_is_rejected() {
        for value in ["sk_live_abc", "rk_test_abc", "whsec_abc"] {
            let mut s = minimal();
            s.stripe.key = SecretRef(value.into());
            assert_eq!(
                s.validate(),
                vec![SettingsProblem::SecretRefLooksLikeSecret {
                    field: "stripe.key"
                }],
                "{value}"
            );
            let mut s = minimal();
            s.webhooks.signing_secrets = vec![SecretRef("env:WH".into()), SecretRef(value.into())];
            assert_eq!(
                s.validate(),
                vec![SettingsProblem::SecretRefLooksLikeSecret {
                    field: "webhooks.signing_secrets"
                }],
                "{value}"
            );
        }
        let mut s = minimal();
        s.stripe.key = SecretRef("env:sk_KEY".into());
        assert!(
            s.validate().is_empty(),
            "a reference merely naming sk_ is fine"
        );
    }

    #[test]
    fn webhooks_need_a_signing_secret() {
        let mut s = minimal();
        s.stripe.sources.webhooks = true;
        assert!(s.validate().iter().any(|x| matches!(
            x,
            SettingsProblem::OutOfRange {
                field: "webhooks.signing_secrets",
                ..
            }
        )));
    }

    #[test]
    fn the_helper_mappings_are_valid() {
        assert!(mapping::validate(EntityType::InvoiceLineItem, &line_item_mapping("l")).is_empty());
        assert!(mapping::validate(EntityType::Invoice, &invoice_mapping("i")).is_empty());
    }

    #[test]
    fn a_child_mapping_needs_its_parent_and_tables_are_unique() {
        let mut s = minimal();
        s.mappings
            .insert(EntityType::InvoiceLineItem, line_item_mapping("lines"));
        assert!(
            s.validate()
                .contains(&SettingsProblem::MissingParentMapping {
                    kind: EntityType::InvoiceLineItem,
                    parent: EntityType::Invoice
                })
        );
        s.mappings
            .insert(EntityType::Invoice, invoice_mapping("customers"));
        assert!(s.validate().contains(&SettingsProblem::DuplicateTable {
            table: "customers".into()
        }));
    }

    #[test]
    fn mapping_problems_carry_their_type() {
        let mut s = minimal();
        s.mappings
            .get_mut(&EntityType::Customer)
            .unwrap()
            .api_version = ApiVersion("x".into());
        assert!(matches!(
            &s.validate()[..],
            [SettingsProblem::Mapping {
                kind: EntityType::Customer,
                problem: MappingProblem::UnsupportedVersion { .. }
            }]
        ));
    }
}
