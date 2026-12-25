mod settlement;

#[path = "../../tests/support/mod.rs"]
mod support;

use super::*;
use crate::facts::{FactPage, PendingObligation};
use crate::panels::PreparedPanelValue;
use lico_extension_contracts::ui::{Contribution, ContributionKind, Series};
use lico_extension_contracts::usage::CostObservation;
use lico_extension_contracts::usage::{MetricValue, Quality, Temporality, UsageObservation};
use std::collections::BTreeMap;
use token_usage_detector::metrics as general;

#[derive(Default)]
struct MemoryFacts {
    facts: BTreeMap<String, MeteringFact>,
    records: u64,
    retracts: u64,
    reads: std::cell::Cell<u64>,
}

impl CoreUsageFacts for MemoryFacts {
    fn record(&mut self, fact: MeteringFact) -> FactReceipt {
        self.records += 1;
        fact.validate().expect("the package records valid facts");
        let fact_id = fact.fact_id.clone();
        let outcome = match self.facts.get(&fact.fact_id) {
            None => FactOutcome::Inserted,
            Some(existing) if existing == &fact => FactOutcome::Unchanged,
            Some(_) => FactOutcome::Updated,
        };
        self.facts.insert(fact.fact_id.clone(), fact);
        FactReceipt { fact_id, outcome }
    }

    fn retract(&mut self, fact_id: &str) -> FactReceipt {
        self.retracts += 1;
        let outcome = if self.facts.remove(fact_id).is_some() {
            FactOutcome::Withdrawn
        } else {
            FactOutcome::UnknownFact
        };
        FactReceipt {
            fact_id: fact_id.to_owned(),
            outcome,
        }
    }

    fn read(&self, _cursor: Option<&str>, limit: usize) -> FactPage {
        self.reads.set(self.reads.get() + 1);
        FactPage {
            facts: self.facts.values().take(limit).cloned().collect(),
            next_cursor: None,
        }
    }

    fn pending(&self) -> Vec<PendingObligation> {
        Vec::new()
    }
}

fn observation(
    source: &str,
    id: &str,
    scope: &str,
    value: &str,
    measurement: Option<&str>,
) -> BoundObservation {
    let observation = UsageObservation {
        schema: lico_extension_contracts::usage::wire::USAGE.to_owned(),
        observation_id: id.to_owned(),
        revision: 1,
        operation: UsageOperation::Upsert,
        source_epoch: "epoch-1".to_owned(),
        scope_ref: scope.to_owned(),
        observed_at: "2026-09-21T00:00:00Z".to_owned(),
        interval_start: None,
        metrics: BTreeMap::from([(
            "licoup.tokens.input".to_owned(),
            MetricValue {
                value: Some(value.to_owned()),
                unit: "tokens".to_owned(),
                temporality: Temporality::Delta,
                quality: Quality::Reported,
                includes: Vec::new(),
            },
        )]),
        cost: None,
    };
    SourceBinding::new(source, "example.agent", "instance-1", 1, "epoch-1", [scope])
        .expect("binding")
        .bind_observation(observation, measurement)
        .expect("bound")
}

fn retraction(source: &str, id: &str, scope: &str) -> BoundObservation {
    let observation = UsageObservation {
        schema: lico_extension_contracts::usage::wire::USAGE.to_owned(),
        observation_id: id.to_owned(),
        revision: 2,
        operation: UsageOperation::Retract,
        source_epoch: "epoch-1".to_owned(),
        scope_ref: scope.to_owned(),
        observed_at: "2026-09-21T00:01:00Z".to_owned(),
        interval_start: None,
        metrics: BTreeMap::new(),
        cost: None,
    };
    SourceBinding::new(source, "example.agent", "instance-1", 1, "epoch-1", [scope])
        .expect("binding")
        .bind_observation(observation, None)
        .expect("bound")
}

fn owner_report(source: &str, id: &str, measurement: Option<&str>) -> BoundObservation {
    let mut bound = observation(source, id, "scope-1", "7", measurement);
    bound.observation.schema = token_usage_detector::usage::wire::USAGE.to_owned();
    let reading = bound
        .observation
        .metrics
        .remove("licoup.tokens.input")
        .unwrap();
    bound
        .observation
        .metrics
        .insert(general::TOKENS_INPUT.into(), reading);
    bound
}

fn panel() -> Contribution {
    Contribution {
        schema: lico_extension_contracts::wire::UI.to_owned(),
        id: "org.licoland.feature.analytics/usage-panel".to_owned(),
        kind: ContributionKind::MetricPanel,
        title: "Usage".to_owned(),
        required_profile: Some("usage-metric".to_owned()),
        resource_ref: None,
        resource_format: None,
        action_ref: None,
        fields: Vec::new(),
        series: vec![Series {
            metric: "licoup.tokens.input".to_owned(),
            label: "Input tokens".to_owned(),
            unit: "tokens".to_owned(),
        }],
    }
}

fn active<'a>(
    facts: &'a mut MemoryFacts,
    authority: AuthorityPolicy,
    correlation: CorrelationPolicy,
) -> AnalyticsPackage<'a, MemoryFacts> {
    AnalyticsPackage::activate(
        facts,
        PackageFacts::local_import(true),
        AnalyticsConfig::new(authority, correlation, 1),
    )
    .expect("active")
}

#[test]
fn activating_requires_the_capability_and_starts_nothing_when_absent() {
    let mut facts = MemoryFacts::default();
    let failure = AnalyticsPackage::activate(
        &mut facts,
        PackageFacts::local_import(false),
        AnalyticsConfig::new(AuthorityPolicy::new(), CorrelationPolicy::none(), 1),
    )
    .expect_err("not enabled");
    assert_eq!(failure.code, "capability_unavailable");
    assert_eq!(failure.recovery, RecoveryAction::InstallOrRetryRuntime);
    assert_eq!(
        AnalyticsPackage::<MemoryFacts>::capability_state(PackageFacts::local_import(false))
            .describe(),
        "installed-not-enabled"
    );

    let mut active = active(
        &mut facts,
        AuthorityPolicy::new(),
        CorrelationPolicy::none(),
    );
    assert_eq!(active.state(), PackageState::Active);
    assert_eq!(active.scrapers(), 0);
    assert_eq!(active.collection_attempts(), 0);
    assert!(
        active
            .panels_mut()
            .mount(
                &[panel()],
                &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric]
            )
            .mounted
            .len()
            == 1
    );
}

#[test]
fn one_call_from_three_sources_settles_once_and_corrects_in_place() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([
            crate::policy::SourceGrant::new("source:graph#1", true),
            crate::policy::SourceGrant::new("source:agent#1", true),
            crate::policy::SourceGrant::new("source:gateway#1", true),
        ]),
        CorrelationPolicy::explicit(["source:gateway#1", "source:agent#1", "source:graph#1"]),
    );
    for source in ["source:graph#1", "source:agent#1", "source:gateway#1"] {
        package
            .configure_source(
                SourceBinding::new(source, "example.agent", "i", 1, "epoch-1", ["scope-1"])
                    .expect("binding"),
                true,
            )
            .expect("configured");
    }
    let first = package
        .admit(observation(
            "source:graph#1",
            "obs-graph",
            "scope-1",
            "120",
            Some("call-7"),
        ))
        .expect("admitted");
    assert!(matches!(first, Admission::Recorded(_)));
    let second = package
        .admit(observation(
            "source:gateway#1",
            "obs-gateway",
            "scope-1",
            "118",
            Some("call-7"),
        ))
        .expect("admitted");
    assert!(
        matches!(second, Admission::Recorded(_)),
        "the higher-priority report updates the same fact"
    );
    assert_eq!(package.facts().facts.len(), 1);
    let fact = package.facts().facts.values().next().expect("one fact");
    assert_eq!(fact.value.as_deref(), Some("118"));
    assert_eq!(fact.source_ref, "source:gateway#1");
    assert_eq!(package.facts().records, 2, "one fact, corrected once");
}

#[test]
fn both_c11_spellings_corroborate_one_settlement() {
    let mut facts = MemoryFacts::default();
    let sources = ["source:first#1", "source:second#1"];
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured(
            sources.map(|source| crate::SourceGrant::new(source, true)),
        ),
        CorrelationPolicy::explicit(sources),
    );
    let first = owner_report(sources[0], "obs-1", Some("call-1"));
    let mut duplicate = first.clone();
    duplicate.observation.metrics.insert(
        "licoup.tokens.input".into(),
        first.observation.metrics[general::TOKENS_INPUT].clone(),
    );
    let failure = package
        .admit(duplicate)
        .expect_err("aliased readings in one report");
    assert_eq!(failure.code, "analytics_double_count_series");
    assert_eq!(failure.field.as_deref(), Some("metrics"));
    assert!(package.index().is_empty());
    assert_eq!(package.facts().records, 0);

    assert!(matches!(
        package.admit(first).unwrap(),
        Admission::Recorded(_)
    ));
    let mut second = observation(sources[1], "obs-2", "scope-1", "7", Some("call-1"));
    second.observation.schema = lico_extension_contracts::wire::USAGE.into();
    assert_eq!(package.admit(second).unwrap(), Admission::Corroborating);
    let page = package.facts().read(None, 10);
    let [fact] = page.facts.as_slice() else {
        panic!("one fact per measurement")
    };
    assert!(fact.eligibility.is_settlement());
    assert_eq!(fact.metric, "licoup.tokens.input");
    assert_eq!(fact.value.as_deref(), Some("7"));
}

#[test]
fn a_single_owner_report_supplies_the_shipped_panel_and_cost_fact() {
    let source = "source:first#1";
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::SourceGrant::new(source, true)]),
        CorrelationPolicy::none(),
    );
    let mut first = owner_report(source, "obs-1", Some("call-1"));
    first.observation.cost = Some(lico_extension_contracts::usage::CostObservation {
        amount: Some("0.07".into()),
        currency: "USD".into(),
        quality: Quality::Reported,
    });
    package.admit(first).expect("admitted");
    let contribution: Contribution =
        serde_json::from_str(include_str!("../../package/contributions/usage-panel.json")).unwrap();
    let report = package.panels_mut().mount(
        std::slice::from_ref(&contribution),
        &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric],
    );
    assert_eq!(&report.mounted, std::slice::from_ref(&contribution.id));
    package.prepare_panel(&contribution.id, "scope-1").unwrap();
    let prepared = package.panels().prepared(&contribution.id).unwrap();
    let point = |id: &str| prepared.points.iter().find(|p| p.metric == id).unwrap();
    assert_eq!(point("licoup.tokens.input").value.as_deref(), Some("7"));
    assert_eq!(point("licoup.cost").value.as_deref(), Some("0.07"));
    assert_eq!(point("licoup.cost").unit, "USD");
    assert_eq!(point("licoup.tokens.output").value, None);
    let facts = &package.facts().facts;
    assert_eq!(facts.len(), 2);
    let cost = &facts["scope-1#measurement:call-1#licoup.cost"];
    assert_eq!(cost.metric, "licoup.cost");
    assert_eq!(cost.value.as_deref(), Some("0.07"));
    assert_eq!(cost.unit, "USD");
    assert!(cost.eligibility.is_settlement());
}

#[test]
fn a_display_only_source_is_shown_but_never_settles() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::policy::SourceGrant::new(
            "source:agent#1",
            false,
        )]),
        CorrelationPolicy::none(),
    );
    package
        .configure_source(
            SourceBinding::new(
                "source:agent#1",
                "example.agent",
                "i",
                1,
                "epoch-1",
                ["scope-1"],
            )
            .expect("binding"),
            false,
        )
        .expect("configured");
    let admission = package
        .admit(observation(
            "source:agent#1",
            "obs-1",
            "scope-1",
            "120",
            None,
        ))
        .expect("admitted");
    assert_eq!(admission, Admission::DisplayOnly);
    assert!(package.facts().facts.is_empty());
    assert_eq!(package.facts().records, 0);
    assert_eq!(package.index().len(), 1, "still available for display");
}

#[test]
fn an_unattributable_pair_records_nothing_new_and_erases_nothing() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([
            crate::policy::SourceGrant::new("source:graph#1", true),
            crate::policy::SourceGrant::new("source:gateway#1", true),
        ]),
        CorrelationPolicy::none(),
    );
    for source in ["source:graph#1", "source:gateway#1"] {
        package
            .configure_source(
                SourceBinding::new(source, "example.agent", "i", 1, "epoch-1", ["scope-1"])
                    .expect("binding"),
                true,
            )
            .expect("configured");
    }
    let mut first = observation("source:graph#1", "obs-graph", "scope-1", "120", None);
    first.observation.cost = Some(usd("0.07"));
    package.admit(first).expect("admitted");
    let mut conflicting = observation("source:gateway#1", "obs-gateway", "scope-1", "118", None);
    conflicting.observation.cost = Some(lico_extension_contracts::usage::CostObservation {
        amount: Some("0.08".into()),
        currency: "USD".into(),
        quality: Quality::Reported,
    });
    let admission = package.admit(conflicting).expect("admitted");
    assert_eq!(admission, Admission::Ambiguous);
    let shipped: Contribution =
        serde_json::from_str(include_str!("../../package/contributions/usage-panel.json")).unwrap();
    package.panels_mut().mount(
        std::slice::from_ref(&shipped),
        &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric],
    );
    package.prepare_panel(&shipped.id, "scope-1").unwrap();
    assert!(
        package
            .panels()
            .prepared(&shipped.id)
            .unwrap()
            .points
            .iter()
            .all(|point| point.value.is_none())
    );
    assert_eq!(
        package.facts().facts.len(),
        2,
        "the settled charge stands; a conflicting report is not a retraction"
    );
    assert_eq!(
        package
            .facts()
            .facts
            .values()
            .find(|fact| fact.metric == "licoup.tokens.input")
            .expect("one fact")
            .value
            .as_deref(),
        Some("120")
    );
    let groups = package.reconcile("scope-1");
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|group| matches!(group, Reconciliation::Ambiguous { candidates, .. } if candidates.len() == 2)));
    assert!(groups.iter().any(|group| group.metric() == "licoup.cost"));
}

fn usd(amount: &str) -> CostObservation {
    CostObservation {
        amount: Some(amount.to_owned()),
        currency: "USD".into(),
        quality: Quality::Reported,
    }
}

#[test]
fn cost_settles_once_per_measurement_independently_of_the_token_winners() {
    let high = "source:high";
    let low = "source:low";
    for order in [[high, low], [low, high]] {
        let mut facts = MemoryFacts::default();
        let mut package = active(
            &mut facts,
            AuthorityPolicy::host_configured([high, low].map(|s| crate::SourceGrant::new(s, true))),
            CorrelationPolicy::explicit([high, low]),
        );
        for source in order {
            let mut report = observation(source, "report", "scope-1", "7", Some("call-1"));
            report.observation.cost = Some(usd(if source == high { "0.07" } else { "0.20" }));
            if source == low {
                report.observation.metrics.insert(
                    "licoup.tokens.output".into(),
                    MetricValue::reported("5", "tokens", Temporality::Delta),
                );
            }
            package.admit(report).unwrap();
        }
        assert_eq!(package.facts().facts.len(), 3);
        for (metric, source, value) in [
            ("licoup.tokens.input", high, "7"),
            ("licoup.tokens.output", low, "5"),
            ("licoup.cost", high, "0.07"),
        ] {
            let fact = &package.facts().facts[&format!("scope-1#measurement:call-1#{metric}")];
            assert_eq!(fact.source_ref, source);
            assert_eq!(fact.value.as_deref(), Some(value));
            assert!(fact.eligibility.is_settlement());
        }
        assert!(package.reconcile("scope-1").iter().any(|g| matches!(g, Reconciliation::Settled { metric, authoritative, corroborating, .. } if metric == "licoup.cost" && authoritative.source_ref() == high && corroborating.len() == 1)));
        let shipped: Contribution =
            serde_json::from_str(include_str!("../../package/contributions/usage-panel.json"))
                .unwrap();
        package.panels_mut().mount(
            std::slice::from_ref(&shipped),
            &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric],
        );
        package.prepare_panel(&shipped.id, "scope-1").unwrap();
        let cost = package
            .panels()
            .prepared(&shipped.id)
            .unwrap()
            .points
            .iter()
            .find(|p| p.metric == "licoup.cost")
            .unwrap();
        assert_eq!(cost.value.as_deref(), Some("0.07"));
        assert_eq!(cost.unit, "USD");
        package
            .admit(retraction(high, "report", "scope-1"))
            .unwrap();
        assert_eq!(
            package.facts().facts["scope-1#measurement:call-1#licoup.cost"].source_ref,
            low
        );
        package.admit(retraction(low, "report", "scope-1")).unwrap();
        assert!(package.facts().facts.is_empty());
    }
}

#[test]
fn aliased_otlp_points_have_one_identity_each_and_mismatched_units_are_refused() {
    let source = "source:otlp";
    let binding = SourceBinding::new(
        source,
        "example.vendor",
        "instance",
        1,
        "epoch-1",
        ["scope-1"],
    )
    .unwrap();
    let normalizer = token_usage_detector::normalize::OtlpSumNormalizer::new(
        "example.vendor",
        Quality::Reported,
    )
    .unwrap();
    let mut fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/integration/usage_sources/fixtures/otlp-cumulative.json"
    ))
    .unwrap();
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::SourceGrant::new(source, true)]),
        CorrelationPolicy::none(),
    );
    for name in ["tokens.input", "licoup.tokens.input", "metera.tokens.input"] {
        fixture["name"] = name.into();
        for suffix in ["Z", "+00:00", "-00:00", "+02:00", ".000Z"] {
            let hour = if suffix == "+02:00" { "02" } else { "00" };
            for (point, minute) in fixture["points"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .zip(["05", "10"])
            {
                point["time"] = format!("2026-09-21T{hour}:{minute}:00{suffix}").into();
                point["start"] = format!("2026-09-21T{hour}:00:00{suffix}").into();
            }
            let points = crate::normalize_otlp_sum(&normalizer, &fixture, &binding).unwrap();
            assert_eq!(points.len(), 2);
            for point in points {
                let outcome = package.admit(point).unwrap();
                if name == "tokens.input" && suffix == "Z" {
                    assert!(matches!(outcome, Admission::Recorded(_)));
                } else {
                    assert_eq!(outcome, Admission::Stale);
                }
            }
        }
    }
    assert_eq!(package.facts().facts.len(), 2);
    assert!(
        package
            .facts()
            .facts
            .values()
            .all(|f| f.metric == "licoup.tokens.input" && f.eligibility.is_settlement())
    );
    let amounts: BTreeSet<_> = package
        .facts()
        .facts
        .values()
        .map(|f| f.value.as_deref().unwrap())
        .collect();
    assert_eq!(amounts, BTreeSet::from(["100", "75"]));
    fixture["name"] = "tokens.input".into();
    fixture["unit"] = "bytes".into();
    let failure = crate::normalize_otlp_sum(&normalizer, &fixture, &binding).unwrap_err();
    assert_eq!(failure.code, "usage_unit_mismatch");
    assert_eq!(failure.field.as_deref(), Some("unit"));
    fixture["name"] = "vendor.custom_metric".into();
    fixture["unit"] = "a".repeat(65).into();
    assert_eq!(
        crate::normalize_otlp_sum(&normalizer, &fixture, &binding)
            .unwrap_err()
            .field
            .as_deref(),
        Some("metrics.unit")
    );
}

#[test]
fn invalid_bound_claims_are_refused_without_changing_the_index_or_facts() {
    let source = "source:agent";
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::SourceGrant::new(source, true)]),
        CorrelationPolicy::none(),
    );
    let mut report = observation(source, "obs", "scope-1", "7", None);
    let id = "licoup.tokens.input";
    report.observation.metrics.get_mut(id).unwrap().unit = "bytes".into();
    assert_eq!(
        package.admit(report.clone()).unwrap_err().code,
        "usage_unit_mismatch"
    );
    let reading = report.observation.metrics.remove(id).unwrap();
    report
        .observation
        .metrics
        .insert("example.vendor/items".into(), reading);
    report
        .observation
        .metrics
        .get_mut("example.vendor/items")
        .unwrap()
        .unit = "é".repeat(65);
    assert_eq!(
        package.admit(report.clone()).unwrap_err().field.as_deref(),
        Some("metrics.unit")
    );
    report
        .observation
        .metrics
        .get_mut("example.vendor/items")
        .unwrap()
        .unit = "é".repeat(64);
    crate::canonicalize_bound_observation(report.clone()).expect("64 characters, not bytes");
    for alias in ["metera.cost", "licoup.cost"] {
        let mut duplicate = report.clone();
        duplicate.observation.cost = Some(usd("0.07"));
        duplicate.observation.metrics.insert(
            alias.into(),
            MetricValue::reported("0.07", "currency", Temporality::Delta),
        );
        assert_eq!(
            package.admit(duplicate).unwrap_err().code,
            "analytics_double_count_series"
        );
    }
    for (field, bad) in [
        ("observedAt", "2025-02-29T10:00:00Z"),
        ("intervalStart", "2025-10-02T10:00:00"),
        ("sourceEpoch", &"e".repeat(161)),
        ("scopeRef", &"s".repeat(161)),
        ("observationId", &"é".repeat(161)),
    ] {
        let mut invalid = report.clone();
        match field {
            "observedAt" => invalid.observation.observed_at = bad.into(),
            "intervalStart" => invalid.observation.interval_start = Some(bad.into()),
            "sourceEpoch" => invalid.observation.source_epoch = bad.into(),
            "scopeRef" => invalid.observation.scope_ref = bad.into(),
            _ => invalid.observation.observation_id = bad.into(),
        }
        assert_eq!(
            package.admit(invalid).unwrap_err().field.as_deref(),
            Some(field)
        );
    }
    assert!(package.index().is_empty());
    assert_eq!(package.facts().records, 0);
}

#[test]
fn a_retraction_withdraws_its_own_fact_only() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::policy::SourceGrant::new("source:agent#1", true)]),
        CorrelationPolicy::none(),
    );
    package
        .configure_source(
            SourceBinding::new(
                "source:agent#1",
                "example.agent",
                "i",
                1,
                "epoch-1",
                ["scope-1"],
            )
            .expect("binding"),
            true,
        )
        .expect("configured");
    package
        .admit(observation(
            "source:agent#1",
            "obs-1",
            "scope-1",
            "120",
            None,
        ))
        .expect("admitted");
    assert_eq!(package.facts().facts.len(), 1);
    let admission = package
        .admit(retraction("source:agent#1", "obs-1", "scope-1"))
        .expect("admitted");
    match admission {
        Admission::Retracted(receipt) => assert_eq!(receipt.outcome, FactOutcome::Withdrawn),
        other => panic!("expected a withdrawal, got {other:?}"),
    }
    assert!(package.facts().facts.is_empty());
}

#[test]
fn uninstall_releases_panels_and_sources_but_not_facts() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::policy::SourceGrant::new("source:agent#1", true)]),
        CorrelationPolicy::none(),
    );
    package
        .configure_source(
            SourceBinding::new(
                "source:agent#1",
                "example.agent",
                "i",
                1,
                "epoch-1",
                ["scope-1"],
            )
            .expect("binding"),
            true,
        )
        .expect("configured");
    package.start_scraper("source:agent#1").expect("scraper");
    package.panels_mut().mount(
        &[panel()],
        &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric],
    );
    package
        .panels_mut()
        .install_prepared(PreparedPanelValue::from_readings(
            &panel(),
            1,
            &BTreeMap::new(),
        ))
        .expect("prepared");
    package
        .admit(observation(
            "source:agent#1",
            "obs-1",
            "scope-1",
            "120",
            None,
        ))
        .expect("admitted");
    assert_eq!(package.facts().facts.len(), 1);

    let ticket = package.begin_read().expect("read");
    let drain = package.begin_uninstall().expect("draining");
    assert_eq!(drain.state, PackageState::Draining);
    assert_eq!(drain.withdrawn_contributions.len(), 1);
    assert_eq!(drain.dropped_prepared, 1);
    assert_eq!(drain.released_scrapers.len(), 1);
    assert!(drain.facts_preserved);
    assert!(matches!(
        package.admit(observation("source:agent#1", "obs-2", "scope-1", "10", None)),
        Err(failure) if failure.code == "analytics_package_inactive"
    ));
    assert_eq!(
        package
            .complete_uninstall()
            .expect_err("drain pending")
            .code,
        "analytics_drain_pending"
    );

    package.finish_read(ticket);
    let done = package.complete_uninstall().expect("complete");
    assert_eq!(done.state, PackageState::Removed);
    assert_eq!(done.dropped_observations, 1);
    assert_eq!(done.released_sources, vec!["source:agent#1".to_owned()]);
    assert!(done.facts_preserved);
    drop(package);
    assert_eq!(
        facts.facts.len(),
        1,
        "the core fact survives every surface of the package"
    );
}

/// The lifecycle the package follows is the one it declares.
///
/// The table lives in `resources/state-machines/package.json` and is
/// compiled by `build.rs`, so a declaration this module does not follow is a
/// build failure rather than a comment that has drifted.
#[test]
fn the_declared_state_machine_is_the_only_lifecycle_the_package_follows() {
    use crate::state_machine::analytics_package as machine;

    assert_eq!(machine::MACHINE_ID, "analytics.package");
    assert_eq!(machine::INITIAL, PackageState::NotInstalled);
    assert_eq!(machine::ALL_STATES.len(), 4);
    assert_eq!(machine::ALL_EVENTS.len(), 3);

    // The declared edges, and only those.
    assert_eq!(
        machine::transition(PackageState::NotInstalled, machine::Event::Activate),
        Some(PackageState::Active)
    );
    assert_eq!(
        machine::transition(PackageState::Active, machine::Event::BeginUninstall),
        Some(PackageState::Draining)
    );
    assert_eq!(
        machine::transition(PackageState::Draining, machine::Event::BeginUninstall),
        Some(PackageState::Draining),
        "asking twice to drain is the same state, not a second transition"
    );
    assert_eq!(
        machine::transition(PackageState::Draining, machine::Event::CompleteUninstall),
        Some(PackageState::Removed)
    );
    assert_eq!(
        machine::transition(PackageState::Removed, machine::Event::Activate),
        None,
        "a removed package is not reactivated in place"
    );
    assert_eq!(
        machine::transition(PackageState::Active, machine::Event::CompleteUninstall),
        None,
        "collecting before draining is not a representable transition"
    );

    // The wire names the host reads are the declaration's own spelling.
    assert_eq!(PackageState::Active.id(), "active");
    assert_eq!(PackageState::Draining.id(), "draining");
    assert_eq!(
        PackageState::from_name("removed"),
        Some(PackageState::Removed)
    );
    assert_eq!(PackageState::from_name("unknown"), None);

    // The package moves exactly there: activation lands on the declared
    // state, collection before the drain is refused, and a removed package
    // cannot be uninstalled a second time.
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::new(),
        CorrelationPolicy::none(),
    );
    assert_eq!(package.state(), PackageState::Active);
    assert_eq!(
        package.complete_uninstall().expect_err("not draining").code,
        "analytics_package_inactive"
    );
    package.begin_uninstall().expect("draining");
    package.complete_uninstall().expect("removed");
    assert_eq!(package.state(), PackageState::Removed);
    let refusal = package.begin_uninstall().expect_err("removed once");
    assert_eq!(refusal.code, "analytics_package_inactive");
    assert_eq!(refusal.presentation_args.get("state"), Some("removed"));
    assert_eq!(
        package.complete_uninstall().expect_err("nothing left").code,
        "analytics_package_inactive"
    );
}

#[test]
fn a_pull_pages_a_source_without_scraping_and_a_stale_cursor_is_refused() {
    let mut facts = MemoryFacts::default();
    let mut package = active(
        &mut facts,
        AuthorityPolicy::host_configured([crate::policy::SourceGrant::new("source:agent#1", true)]),
        CorrelationPolicy::none(),
    );
    package
        .configure_source(
            SourceBinding::new(
                "source:agent#1",
                "example.agent",
                "i",
                1,
                "epoch-1",
                ["scope-1"],
            )
            .expect("binding"),
            true,
        )
        .expect("configured");
    for index in 0..3 {
        package
            .admit(owner_report(
                "source:agent#1",
                &format!("obs-{index}"),
                None,
            ))
            .expect("admitted");
    }
    let first = package
        .pull(
            "source:agent#1",
            &QueryRequest::new("scope-1", None, Some(2)).expect("request"),
        )
        .expect("page");
    assert_eq!(first.observations.len(), 2);
    assert!(first.has_more);
    assert_eq!(package.collection_attempts(), 0, "a read is not a scrape");
    let second = package
        .pull(
            "source:agent#1",
            &QueryRequest::new("scope-1", first.next_cursor.clone(), Some(2)).expect("request"),
        )
        .expect("page");
    assert_eq!(second.observations.len(), 1);
    assert!(!second.has_more);

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase", remote = "DetectorPage")]
    struct ReceivedPage {
        source_epoch: String,
        scope_ref: String,
        #[serde(deserialize_with = "read_observations")]
        observations: Vec<UsageObservation>,
        next_cursor: Option<String>,
        has_more: bool,
    }
    fn read_observations<'de, D: serde::Deserializer<'de>>(
        de: D,
    ) -> Result<Vec<UsageObservation>, D::Error> {
        use serde::Deserialize;
        Vec::<serde_json::Value>::deserialize(de)?
            .into_iter()
            .map(|json| support::read_observation(json).map_err(serde::de::Error::custom))
            .collect()
    }
    for page in [first, second] {
        let mut json = serde_json::to_value(&page).expect("serialize the extension page");
        for observation in json["observations"].as_array().unwrap() {
            assert_eq!(observation["schema"], "licoup.usage-observation.v1");
            assert_eq!(observation["metrics"]["licoup.tokens.input"]["value"], "7");
            assert!(observation["metrics"].get("metera.tokens.input").is_none());
        }
        let decoded = ReceivedPage::deserialize(json.clone()).expect("released page");
        decoded.validate().expect("valid page");
        assert_eq!(decoded, *page);
        json["observations"][0]["schema"] = "metera.usage-observation.v1".into();
        assert!(ReceivedPage::deserialize(json).is_err());
    }

    let stale = Cursor::new("epoch-0", 0).expect("cursor").encode();
    assert_eq!(
        package
            .pull(
                "source:agent#1",
                &QueryRequest::new("scope-1", Some(stale), Some(2)).expect("request")
            )
            .expect_err("stale cursor")
            .code,
        "usage_cursor_epoch_stale"
    );
}
