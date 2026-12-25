use super::*;
use crate::panels::PreparedPoint;

const INPUT: &str = "licoup.tokens.input";
const OUTPUT: &str = "licoup.tokens.output";
const COST: &str = "licoup.cost";
const HIGH: &str = "source:high";
const LOW: &str = "source:low";

fn package(facts: &mut MemoryFacts, ranked: bool) -> AnalyticsPackage<'_, MemoryFacts> {
    active(
        facts,
        AuthorityPolicy::host_configured([HIGH, LOW].map(|s| crate::SourceGrant::new(s, true))),
        if ranked {
            CorrelationPolicy::explicit([HIGH, LOW])
        } else {
            CorrelationPolicy::none()
        },
    )
}

fn report(
    source: &str,
    id: &str,
    call: &str,
    metric: &str,
    tokens: &str,
    cost: &str,
) -> BoundObservation {
    let mut bound = observation(source, id, "scope-1", tokens, Some(call));
    let reading = bound.observation.metrics.remove(INPUT).unwrap();
    bound.observation.metrics.insert(metric.to_owned(), reading);
    bound.observation.cost = Some(usd(cost));
    bound
}

fn panel_point(package: &mut AnalyticsPackage<'_, MemoryFacts>, metric: &str) -> PreparedPoint {
    let shipped: Contribution = serde_json::from_str(include_str!(
        "../../../package/contributions/usage-panel.json"
    ))
    .unwrap();
    if package.panels().mounted(&shipped.id).is_none() {
        package.panels_mut().mount(
            std::slice::from_ref(&shipped),
            &[lico_extension_contracts::profile::ExtensionProfile::UsageMetric],
        );
    }
    package.prepare_panel(&shipped.id, "scope-1").unwrap();
    package
        .panels()
        .prepared(&shipped.id)
        .unwrap()
        .points
        .iter()
        .find(|p| p.metric == metric)
        .unwrap()
        .clone()
}

#[test]
fn a_dispute_preserves_only_its_own_live_measurement() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    for bound in [
        report(HIGH, "a", "call-a", INPUT, "10", "0.50"),
        report(HIGH, "b", "call-b", OUTPUT, "15", "0.20"),
        report(LOW, "disputed", "call-b", OUTPUT, "15", "0.25"),
    ] {
        p.admit(bound).unwrap();
    }
    assert_eq!(panel_point(&mut p, COST).quality, Quality::Unknown);
    p.admit(retraction(HIGH, "a", "scope-1")).unwrap();
    let live = &p.facts().facts;
    assert_eq!(live.len(), 2);
    assert!(live.keys().all(|id| id.contains("#measurement:call-b#")));
    assert_eq!(
        live["scope-1#measurement:call-b#licoup.cost"]
            .value
            .as_deref(),
        Some("0.20")
    );
    p.admit(retraction(HIGH, "b", "scope-1")).unwrap();
    assert_eq!(
        p.facts().facts["scope-1#measurement:call-b#licoup.cost"]
            .value
            .as_deref(),
        Some("0.25")
    );
    let mut superseding = observation(LOW, "disputed", "scope-1", "9", Some("call-c"));
    superseding.observation.revision = 2;
    p.admit(superseding).unwrap();
    assert_eq!(p.facts().facts.len(), 1);
    assert_eq!(p.facts().facts.values().next().unwrap().metric, INPUT);
}

#[test]
fn moving_a_report_into_a_dispute_does_not_preserve_its_old_charge() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    let mut moved = report(HIGH, "a", "call-a", INPUT, "10", "0.50");
    p.admit(moved.clone()).unwrap();
    p.admit(report(LOW, "b", "call-b", INPUT, "15", "0.20"))
        .unwrap();
    moved.measurement_ref = Some("call-b".into());
    moved.observation.revision = 2;
    p.admit(moved).unwrap();
    assert_eq!(p.facts().facts.len(), 2);
    assert!(
        p.facts()
            .facts
            .keys()
            .all(|id| id.contains("#measurement:call-b#"))
    );

    let mut corrected = observation(LOW, "b", "scope-2", "1", Some("call-c"));
    corrected.observation.revision = 2;
    p.admit(corrected).unwrap();
    assert_eq!(
        p.facts().facts["scope-1#measurement:call-b#licoup.cost"]
            .value
            .as_deref(),
        Some("0.50")
    );
    assert_eq!(
        p.facts().facts["scope-2#measurement:call-c#licoup.tokens.input"]
            .value
            .as_deref(),
        Some("1")
    );
}

#[test]
fn priority_resolves_all_revisions_of_the_winning_source_first() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    let hi1 = report(HIGH, "obs-1", "call", INPUT, "10", "0.07");
    let mut hi2 = report(HIGH, "obs-2", "call", INPUT, "10", "0.09");
    hi2.observation.revision = 2;
    let low = report(LOW, "obs-3", "call", OUTPUT, "20", "0.20");
    let reports = [hi1.clone(), low.clone(), hi2.clone()];
    for b in [hi1, hi2.clone(), low] {
        p.admit(b).unwrap();
    }
    assert_eq!(
        p.facts().facts["scope-1#measurement:call#licoup.cost"]
            .value
            .as_deref(),
        Some("0.09")
    );
    let policy = CorrelationPolicy::explicit([HIGH, LOW]);
    let reconciled = crate::correlation::reconcile(&reports, &policy);
    assert!(reconciled.iter().any(|r| matches!(r, Reconciliation::Settled {metric, authoritative, corroborating, ..}
        if metric == COST && authoritative.key() == hi2.key()
            && corroborating.iter().map(|b| b.observation.observation_id.as_str()).eq(["obs-1","obs-3"]))));
    let mut tied = hi2.clone();
    tied.observation.observation_id = "tied".into();
    tied.observation.cost = Some(usd("0.11"));
    p.admit(tied).unwrap();
    assert_eq!(panel_point(&mut p, COST).quality, Quality::Unknown);
    assert!(p.reconcile("scope-1").iter().any(|r| matches!(r, Reconciliation::Ambiguous {metric, candidates, ..} if metric == COST && candidates.len() == 4)));
}

#[test]
fn scope_totals_are_exact_and_quality_is_not_promoted() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    let mut a = report(HIGH, "a", "call-a", INPUT, "10", "0.07");
    let mut b = report(HIGH, "b", "call-b", INPUT, "15", "0.20");
    p.admit(a.clone()).unwrap();
    p.admit(b.clone()).unwrap();
    let cost = panel_point(&mut p, COST);
    assert_eq!(
        (cost.value.as_deref(), cost.unit.as_str(), cost.quality),
        (Some("0.27"), "USD", Quality::Reported)
    );
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("25"));
    b.observation.cost.as_mut().unwrap().currency = "EUR".into();
    b.observation.metrics.get_mut(INPUT).unwrap().quality = Quality::Estimated;
    b.observation.revision += 1;
    p.admit(b.clone()).unwrap();
    assert_eq!(panel_point(&mut p, COST).quality, Quality::Unknown);
    assert_eq!(panel_point(&mut p, INPUT).quality, Quality::Estimated);
    for report in [&mut b, &mut a] {
        report.observation.revision += 1;
        report.observation.cost = Some(CostObservation {
            currency: "USD".into(),
            amount: None,
            quality: Quality::Unknown,
        });
        p.admit(report.clone()).unwrap();
        let cost = panel_point(&mut p, COST);
        if report.observation.observation_id == "b" {
            assert_eq!(
                (cost.value.as_deref(), cost.quality),
                (Some("0.07"), Quality::Estimated)
            );
        } else {
            assert_eq!((cost.value, cost.quality), (None, Quality::Unknown));
        }
    }
}

fn counter(id: &str, minute: &str, value: Option<&str>, anchored: bool) -> BoundObservation {
    let mut report = observation(HIGH, id, "scope-1", value.unwrap_or("0"), None);
    report.observation.observed_at = format!("2026-09-21T00:{minute}:00Z");
    report.observation.interval_start = anchored.then(|| "2026-09-21T00:00:00Z".into());
    let v = report.observation.metrics.get_mut(INPUT).unwrap();
    v.temporality = Temporality::Cumulative;
    if value.is_none() {
        v.value = None;
        v.quality = Quality::Unknown;
    }
    report
}

fn fact_values(p: &AnalyticsPackage<'_, MemoryFacts>) -> Vec<Option<String>> {
    p.facts().facts.values().map(|f| f.value.clone()).collect()
}

fn linked_counter(
    source: &str,
    id: &str,
    measurement: &str,
    minute: &str,
    raw: &str,
) -> BoundObservation {
    let mut b = counter(id, minute, Some(raw), true);
    b.binding.source_ref = source.into();
    b.measurement_ref = Some(measurement.into());
    b
}

fn in_epoch(mut bound: BoundObservation, epoch: &str) -> BoundObservation {
    bound.binding.source_epoch = epoch.into();
    bound.observation.source_epoch = epoch.into();
    bound
}

fn assert_input_fact(
    p: &AnalyticsPackage<'_, MemoryFacts>,
    measurement: &str,
    source: &str,
    value: &str,
) {
    let f = &p.facts().facts[&format!("scope-1#measurement:{measurement}#{INPUT}")];
    assert_eq!(
        (f.source_ref.as_str(), f.value.as_deref()),
        (source, Some(value)),
        "{measurement}"
    );
}

fn with_display_source(facts: &mut MemoryFacts) -> AnalyticsPackage<'_, MemoryFacts> {
    active(
        facts,
        AuthorityPolicy::host_configured([
            crate::SourceGrant::new(HIGH, true),
            crate::SourceGrant::new(LOW, false),
        ]),
        CorrelationPolicy::explicit([HIGH, LOW]),
    )
}

#[test]
fn a_display_only_delta_cannot_reduce_a_settlement_checkpoint() {
    let mut facts = MemoryFacts::default();
    let mut p = with_display_source(&mut facts);
    p.admit(linked_counter(HIGH, "a", "first", "05", "100"))
        .unwrap();
    p.admit(linked_counter(HIGH, "b", "second", "10", "175"))
        .unwrap();
    let mut display = linked_counter(LOW, "c", "middle", "07", "30");
    display
        .observation
        .metrics
        .get_mut(INPUT)
        .unwrap()
        .temporality = Temporality::Delta;
    let admission = p.admit(display).unwrap();
    assert_eq!(p.facts().facts.len(), 2);
    assert_input_fact(&p, "first", HIGH, "100");
    assert_input_fact(&p, "second", HIGH, "75");
    assert_eq!(admission, Admission::DisplayOnly);
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("175"));
}

#[test]
fn the_same_anchor_in_a_new_epoch_starts_a_separate_counter() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    p.admit(in_epoch(
        linked_counter(HIGH, "a", "first", "05", "100"),
        "epoch-a",
    ))
    .unwrap();
    p.admit(in_epoch(
        linked_counter(HIGH, "b", "second", "10", "130"),
        "epoch-b",
    ))
    .unwrap();
    assert_eq!(p.facts().facts.len(), 2);
    assert_input_fact(&p, "first", HIGH, "100");
    assert_input_fact(&p, "second", HIGH, "130");
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("230"));
}

#[test]
fn a_display_only_corroborator_cannot_link_ledger_epochs() {
    let mut facts = MemoryFacts::default();
    let mut p = with_display_source(&mut facts);
    p.admit(linked_counter(HIGH, "a", "first", "05", "100"))
        .unwrap();
    p.admit(in_epoch(
        linked_counter(HIGH, "b", "second", "10", "130"),
        "epoch-b",
    ))
    .unwrap();
    p.admit(linked_counter(LOW, "c", "second", "10", "130"))
        .unwrap();
    assert_eq!(p.facts().facts.len(), 2);
    assert_input_fact(&p, "first", HIGH, "100");
    assert_input_fact(&p, "second", HIGH, "130");
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("130"));
}

#[test]
fn unrelated_epoch_steps_and_disputes_do_not_change_a_checkpoint() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    p.admit(linked_counter(HIGH, "a", "first", "05", "100"))
        .unwrap();
    p.admit(linked_counter(HIGH, "b", "second", "10", "175"))
        .unwrap();
    let mut step = in_epoch(linked_counter(LOW, "c", "middle", "07", "30"), "epoch-b");
    step.observation.metrics.get_mut(INPUT).unwrap().temporality = Temporality::Delta;
    p.admit(step.clone()).unwrap();
    assert_input_fact(&p, "second", HIGH, "75");
    assert_input_fact(&p, "middle", LOW, "30");
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("205"));
    step.observation.observation_id = "tie".into();
    step.observation.metrics.get_mut(INPUT).unwrap().value = Some("20".into());
    assert_eq!(p.admit(step).unwrap(), Admission::Ambiguous);
    assert_input_fact(&p, "second", HIGH, "75");
    assert_eq!(panel_point(&mut p, INPUT).quality, Quality::Unknown);

    for (source, epoch) in [(HIGH, "epoch-1"), (LOW, "epoch-b")] {
        let mut link = linked_counter(source, "d", "shared", "15", "5");
        link.observation.metrics.get_mut(INPUT).unwrap().temporality = Temporality::Delta;
        p.admit(in_epoch(link, epoch)).unwrap();
    }
    assert_input_fact(&p, "second", HIGH, "75");
    for (source, epoch) in [(HIGH, "epoch-1"), (LOW, "epoch-b")] {
        let link = linked_counter(source, "e", "checkpoint", "20", "200");
        p.admit(in_epoch(link, epoch)).unwrap();
    }
    assert!(
        !p.facts()
            .facts
            .contains_key(&format!("scope-1#measurement:second#{INPUT}"))
    );
    assert_input_fact(&p, "first", HIGH, "100");
    assert_input_fact(&p, "shared", HIGH, "5");
}

#[test]
fn a_new_winner_does_not_erase_the_other_sources_counter_baseline() {
    let modes = [
        None,
        Some(Temporality::Cumulative),
        Some(Temporality::Delta),
    ];
    for high_epoch in ["epoch-1", "epoch-high"] {
        for first in modes {
            for second in modes {
                let mut facts = MemoryFacts::default();
                let mut p = package(&mut facts, true);
                p.admit(linked_counter(LOW, "a", "first", "05", "100"))
                    .unwrap();
                p.admit(linked_counter(LOW, "b", "second", "10", "175"))
                    .unwrap();
                for (measurement, minute, raw, step, mode) in [
                    ("first", "05", "100", "100", first),
                    ("second", "10", "175", "75", second),
                ] {
                    if let Some(temporality) = mode {
                        let amount = if temporality == Temporality::Delta {
                            step
                        } else {
                            raw
                        };
                        let mut high =
                            linked_counter(HIGH, measurement, measurement, minute, amount);
                        high.observation.metrics.get_mut(INPUT).unwrap().temporality = temporality;
                        p.admit(in_epoch(high, high_epoch)).unwrap();
                    }
                }
                assert_eq!(p.facts().facts.len(), 2);
                for (measurement, mode, value) in
                    [("first", first, "100"), ("second", second, "75")]
                {
                    assert_input_fact(
                        &p,
                        measurement,
                        if mode.is_some() { HIGH } else { LOW },
                        value,
                    );
                }
                assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("175"));
            }
        }
    }
}

#[test]
fn linked_epochs_share_the_middle_step_when_the_winner_misses_it() {
    for (mode, amount) in [(Temporality::Cumulative, "175"), (Temporality::Delta, "75")] {
        let mut facts = MemoryFacts::default();
        let mut p = package(&mut facts, true);
        for (source, epoch, measurement, minute, value) in [
            (LOW, "epoch-low", "first", "05", "100"),
            (LOW, "epoch-low", "second", "10", amount),
            (LOW, "epoch-low", "third", "15", "200"),
            (HIGH, "epoch-high", "first", "05", "100"),
            (HIGH, "epoch-high", "third", "15", "200"),
        ] {
            let mut report = linked_counter(source, measurement, measurement, minute, value);
            if measurement == "second" {
                report
                    .observation
                    .metrics
                    .get_mut(INPUT)
                    .unwrap()
                    .temporality = mode;
            }
            p.admit(in_epoch(report, epoch)).unwrap();
        }
        assert_eq!(p.facts().facts.len(), 3);
        assert_input_fact(&p, "first", HIGH, "100");
        assert_input_fact(&p, "second", LOW, "75");
        assert_input_fact(&p, "third", HIGH, "25");
        assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("200"));
    }
}

fn epoch_reading(
    source: &str,
    call: &str,
    minute: &str,
    raw: &str,
    mode: Temporality,
) -> BoundObservation {
    let epoch = if source == HIGH { "epoch-a" } else { "epoch-b" };
    let mut b = in_epoch(linked_counter(source, call, call, minute, raw), epoch);
    b.observation.metrics.get_mut(INPUT).unwrap().temporality = mode;
    b
}

#[test]
fn corroborating_a_call_does_not_merge_independent_counter_origins() {
    use Temporality::{Cumulative, Delta};
    for (mode, high, low, high_start, low_start) in [
        (Delta, "5", "5", "00", "00"),
        (Cumulative, "105", "135", "00", "00"),
        (Cumulative, "105", "105", "00", "01"),
        (Cumulative, "5", "5", "01", "01"),
    ] {
        let mut facts = MemoryFacts::default();
        let mut p = package(&mut facts, true);
        p.admit(epoch_reading(HIGH, "call-1", "05", "100", Cumulative))
            .unwrap();
        p.admit(epoch_reading(LOW, "call-2", "10", "130", Cumulative))
            .unwrap();
        for (source, raw, start) in [(HIGH, high, high_start), (LOW, low, low_start)] {
            let mut third = epoch_reading(source, "call-3", "15", raw, mode);
            third.observation.interval_start = Some(format!("2026-09-21T00:{start}:00Z"));
            p.admit(third).unwrap();
        }
        assert_eq!(p.facts().facts.len(), 3);
        assert_input_fact(&p, "call-1", HIGH, "100");
        assert_input_fact(&p, "call-2", LOW, "130");
        assert_input_fact(&p, "call-3", HIGH, "5");
        assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("235"));
        if mode == Delta {
            p.admit(epoch_reading(HIGH, "call-4", "20", "110", Cumulative))
                .unwrap();
            p.admit(epoch_reading(LOW, "call-5", "25", "140", Cumulative))
                .unwrap();
            assert_input_fact(&p, "call-4", HIGH, "5");
            assert_input_fact(&p, "call-5", LOW, "5");
        }
    }
}

#[test]
fn a_corroborated_delta_advances_a_shared_counter_only_once() {
    use Temporality::{Cumulative, Delta};
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    for (call, minute, value, mode) in [
        ("call-1", "05", "100", Cumulative),
        ("call-2", "10", "75", Delta),
        ("call-3", "15", "200", Cumulative),
    ] {
        for source in [HIGH, LOW] {
            p.admit(epoch_reading(source, call, minute, value, mode))
                .unwrap();
        }
    }
    assert_eq!(p.facts().facts.len(), 3);
    assert_input_fact(&p, "call-1", HIGH, "100");
    assert_input_fact(&p, "call-2", HIGH, "75");
    assert_input_fact(&p, "call-3", HIGH, "25");
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("200"));
}

#[test]
fn cumulative_cost_corroboration_compares_exact_amounts() {
    for (agent, gateway) in [(HIGH, LOW), (LOW, HIGH)] {
        let mut facts = MemoryFacts::default();
        let mut p = package(&mut facts, true);
        for (source, call, minute, amount) in [
            (gateway, "first", "05", "1.00"),
            (gateway, "second", "10", "1.75"),
            (agent, "second", "10", "1.7500"),
        ] {
            let mut report = epoch_reading(source, call, minute, amount, Temporality::Cumulative);
            report.observation.metrics = BTreeMap::from([(
                COST.into(),
                MetricValue::reported(amount, "USD", Temporality::Cumulative),
            )]);
            p.admit(report).unwrap();
        }
        assert_eq!(p.facts().facts.len(), 2);
        let (step, total) = if agent == HIGH {
            ("0.7500", "1.7500")
        } else {
            ("0.75", "1.75")
        };
        for (call, source, value) in [("first", gateway, "1.00"), ("second", HIGH, step)] {
            let f = &p.facts().facts[&format!("scope-1#measurement:{call}#{COST}")];
            assert_eq!(
                (f.source_ref.as_str(), f.unit.as_str(), f.value.as_deref()),
                (source, "USD", Some(value))
            );
        }
        let point = panel_point(&mut p, COST);
        assert_eq!(
            (point.unit.as_str(), point.value.as_deref()),
            ("USD", Some(total))
        );
    }
}

#[test]
fn unlinked_corroboration_updates_both_sources_without_a_second_charge() {
    use Temporality::{Cumulative, Delta};
    for (agent, gateway) in [(HIGH, LOW), (LOW, HIGH)] {
        for (mode, amount) in [(Cumulative, "105"), (Delta, "5")] {
            let mut facts = MemoryFacts::default();
            let mut p = package(&mut facts, true);
            for (source, call, minute, value, temporality) in [
                (agent, "first", "05", "100", Cumulative),
                (gateway, "second", "10", "130", Cumulative),
                (agent, "shared", "15", amount, mode),
                (gateway, "shared", "15", "135", Cumulative),
                (gateway, "next", "20", "140", Cumulative),
            ] {
                let mut report = epoch_reading(source, call, minute, value, temporality);
                if call == "shared" && source == agent {
                    report.observation.revision = 2;
                }
                p.admit(report).unwrap();
            }
            assert_eq!(p.facts().facts.len(), 4);
            assert_input_fact(&p, "first", agent, "100");
            assert_input_fact(&p, "second", gateway, "130");
            assert_input_fact(&p, "shared", HIGH, "5");
            assert_input_fact(&p, "next", gateway, "5");
            assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("240"));
            p.admit(epoch_reading(agent, "agent-next", "25", "110", Cumulative))
                .unwrap();
            assert_input_fact(&p, "agent-next", agent, "5");
            let mut obsolete = epoch_reading(agent, "shared", "15", "180", Cumulative);
            obsolete.observation.observation_id = "obsolete".into();
            p.admit(obsolete).unwrap();
            assert_input_fact(&p, "agent-next", agent, "5");
        }
    }
}

#[test]
fn skewed_unlinked_reports_update_each_counter_at_its_own_time() {
    use Temporality::{Cumulative, Delta};
    for minute in ["13", "15", "17"] {
        for (agent_mode, agent_amount, gateway_mode, gateway_amount) in [
            (Cumulative, "105", Cumulative, "135"),
            (Delta, "5", Cumulative, "135"),
            (Cumulative, "105", Delta, "5"),
            (Delta, "5", Delta, "5"),
        ] {
            let mut facts = MemoryFacts::default();
            let mut p = package(&mut facts, true);
            for (source, call, time, value, mode) in [
                (HIGH, "a", "05", "100", Cumulative),
                (LOW, "b", "10", "130", Cumulative),
                (LOW, "next", "16", "140", Cumulative),
                (HIGH, "shared", minute, agent_amount, agent_mode),
                (LOW, "shared", "15", gateway_amount, gateway_mode),
            ] {
                p.admit(epoch_reading(source, call, time, value, mode))
                    .unwrap();
            }
            assert_eq!(p.facts().facts.len(), 4);
            for (call, source, step) in [
                ("a", HIGH, "100"),
                ("b", LOW, "130"),
                ("shared", HIGH, "5"),
                ("next", LOW, "5"),
            ] {
                assert_input_fact(&p, call, source, step);
            }
            assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("240"));
        }
    }
}

#[test]
fn skewed_linked_checkpoint_replays_early_without_redating_the_fact() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    for (source, call, minute, amount) in [
        (LOW, "first", "05", "100"),
        (LOW, "second", "15", "175"),
        (LOW, "third", "16", "200"),
        (HIGH, "second", "17", "175"),
    ] {
        p.admit(epoch_reading(
            source,
            call,
            minute,
            amount,
            Temporality::Cumulative,
        ))
        .unwrap();
    }
    assert_eq!(p.facts().facts.len(), 3);
    assert_input_fact(&p, "first", LOW, "100");
    assert_input_fact(&p, "second", HIGH, "75");
    assert_input_fact(&p, "third", LOW, "25");
    assert_eq!(
        p.facts().facts[&format!("scope-1#measurement:second#{INPUT}")].observed_at,
        "2026-09-21T00:17:00Z"
    );
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("200"));
}

#[test]
fn only_an_undisputed_current_peer_revision_can_schedule_a_checkpoint() {
    use Temporality::Cumulative;
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    for (source, call, minute, amount) in [
        (LOW, "b", "10", "130"),
        (LOW, "next", "16", "140"),
        (HIGH, "a", "05", "100"),
        (HIGH, "shared", "17", "105"),
    ] {
        p.admit(epoch_reading(source, call, minute, amount, Cumulative))
            .unwrap();
    }
    for (id, minute, amount, revision, expected_next) in [
        ("current", "15", "135", 2, "5"),
        ("obsolete", "14", "132", 1, "5"),
        ("conflicting", "14", "132", 2, "10"),
        ("resolved", "15", "135", 3, "5"),
    ] {
        let mut peer = epoch_reading(LOW, "shared", minute, amount, Cumulative);
        peer.observation.observation_id = id.into();
        peer.observation.revision = revision;
        p.admit(peer).unwrap();
        assert_input_fact(&p, "shared", HIGH, "5");
        assert_input_fact(&p, "next", LOW, expected_next);
    }
}

#[test]
fn superseded_and_disputed_counter_samples_do_not_supply_a_baseline() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    let mut corrected = linked_counter(LOW, "corrected", "first", "05", "100");
    corrected.observation.revision = 2;
    p.admit(corrected).unwrap();
    p.admit(linked_counter(LOW, "older", "first", "07", "150"))
        .unwrap();
    p.admit(linked_counter(LOW, "later", "second", "10", "175"))
        .unwrap();
    p.admit(linked_counter(HIGH, "preferred", "first", "05", "100"))
        .unwrap();
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("175"));
    let mut conflict = linked_counter(LOW, "conflict", "first", "05", "120");
    conflict.observation.revision = 2;
    p.admit(conflict).unwrap();
    assert_eq!(fact_values(&p), [Some("100".into()), Some("75".into())]);
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("175"));
    p.admit(linked_counter(HIGH, "preferred-tie", "first", "05", "120"))
        .unwrap();
    assert_eq!(fact_values(&p), [Some("100".into())]);
    let point = panel_point(&mut p, INPUT);
    assert_eq!(
        (point.value.as_deref(), point.quality),
        (None, Quality::Unknown)
    );
    p.admit(linked_counter(LOW, "recovered", "third", "15", "200"))
        .unwrap();
    assert_eq!(fact_values(&p), [Some("100".into()), Some("25".into())]);
}

#[test]
fn only_genuine_deltas_inside_an_anchor_advance_its_running_total() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    p.admit(counter("a", "01", Some("10"), false)).unwrap();
    p.admit(counter("b", "03", Some("50"), false)).unwrap();
    let mut step = counter("c", "04", Some("0.5"), true);
    let value = step.observation.metrics.get_mut(INPUT).unwrap();
    value.temporality = Temporality::Delta;
    value.quality = Quality::Estimated;
    p.admit(step).unwrap();
    let mut later_origin = counter("d", "05", Some("20"), true);
    later_origin.observation.interval_start = Some("2026-09-21T00:02:00Z".into());
    p.admit(later_origin).unwrap();
    p.admit(counter("e", "06", Some("100"), true)).unwrap();
    let contributions: Vec<_> = p
        .facts()
        .facts
        .values()
        .map(|f| (f.value.as_deref(), f.quality))
        .collect();
    assert_eq!(
        contributions,
        [
            (Some("40"), Quality::Reported),
            (Some("0.5"), Quality::Estimated),
            (Some("20"), Quality::Reported),
            (Some("99.5"), Quality::Estimated)
        ]
    );
}

#[test]
fn an_unknown_delta_between_checkpoints_does_not_become_zero() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    p.admit(counter("a", "01", Some("100"), true)).unwrap();
    let mut unknown = counter("b", "02", None, false);
    unknown
        .observation
        .metrics
        .get_mut(INPUT)
        .unwrap()
        .temporality = Temporality::Delta;
    p.admit(unknown).unwrap();
    p.admit(counter("c", "03", Some("175"), true)).unwrap();
    p.admit(counter("d", "04", Some("200"), true)).unwrap();
    assert_eq!(
        fact_values(&p),
        [Some("100".into()), None, Some("25".into())]
    );
    let point = panel_point(&mut p, INPUT);
    assert_eq!(
        (point.value.as_deref(), point.quality),
        (Some("125"), Quality::Estimated)
    );
}

#[test]
fn a_baseline_only_report_does_not_merge_another_sources_unlinked_calls() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, true);
    p.admit(counter("baseline", "01", Some("100"), false))
        .unwrap();
    for (id, value) in [("first", "10"), ("second", "20")] {
        p.admit(observation(LOW, id, "scope-1", value, None))
            .unwrap();
    }
    assert_eq!(fact_values(&p), [Some("10".into()), Some("20".into())]);
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("30"));
}

#[test]
fn late_samples_recompute_successor_deltas_without_rewriting_raw_readings() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    let first = counter("a", "05", Some("100"), true);
    let last = counter("c", "10", Some("175"), true);
    let key = last.key();
    p.admit(last).unwrap();
    p.admit(first).unwrap();
    assert_eq!(fact_values(&p), [Some("100".into()), Some("75".into())]);
    let mut late = counter("b", "07", Some("140"), true);
    late.observation.observed_at = "2026-09-21T02:07:00+02:00".into();
    late.observation.interval_start = Some("2026-09-21T02:00:00+02:00".into());
    p.admit(late).unwrap();
    assert_eq!(
        fact_values(&p),
        [Some("100".into()), Some("40".into()), Some("35".into())]
    );
    assert_eq!(panel_point(&mut p, INPUT).value.as_deref(), Some("175"));
    let raw = &p.index().get(&key).unwrap().observation.metrics[INPUT];
    assert_eq!(raw.value.as_deref(), Some("175"));
    assert_eq!(raw.temporality, Temporality::Cumulative);
}

#[test]
fn unanchored_baselines_resets_and_unknown_steps_are_not_charges() {
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    p.admit(counter("a", "01", Some("100"), false)).unwrap();
    assert!(p.facts().facts.is_empty());
    for (id, minute, value) in [
        ("b", "02", Some("110")),
        ("c", "03", Some("2")),
        ("d", "04", Some("7")),
        ("e", "05", None),
        ("f", "06", Some("20")),
        ("g", "07", Some("23")),
    ] {
        p.admit(counter(id, minute, value, false)).unwrap();
    }
    assert_eq!(
        fact_values(&p),
        [Some("10".into()), Some("5".into()), Some("3".into())]
    );
    let point = panel_point(&mut p, INPUT);
    assert_eq!(
        (point.value.as_deref(), point.quality),
        (Some("18"), Quality::Estimated)
    );
    p.admit(counter("h", "08", None, true)).unwrap();
    assert_eq!(
        p.facts().facts.values().last().unwrap().quality,
        Quality::Unknown
    );
}

#[test]
fn index_and_direct_reconciliation_refuse_wrong_standard_units_before_mutation() {
    let mut invalid = owner_report(HIGH, "a", None);
    invalid
        .observation
        .metrics
        .get_mut(general::TOKENS_INPUT)
        .unwrap()
        .unit = "bytes".into();
    let mut index = ObservationIndex::new();
    let failure = index.ingest(invalid.clone()).unwrap_err();
    assert_eq!(
        (failure.code.as_str(), failure.field.as_deref()),
        ("usage_unit_mismatch", Some("unit"))
    );
    assert!(index.is_empty());
    assert!(crate::correlation::reconcile(&[invalid], &CorrelationPolicy::none()).is_empty());
}

#[test]
fn assigned_cost_units_and_currency_enum_match_the_wire() {
    let schema: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../schemas/extensions/usage.schema.json"
    ))
    .unwrap();
    let codes = crate::boundary::ISO_4217_CURRENCIES;
    assert!(codes.windows(2).all(|p| p[0] < p[1]));
    assert_eq!(
        serde_json::json!(codes),
        schema["$defs"]["iso4217Currency"]["enum"]
    );
    assert_eq!(
        schema["properties"]["cost"]["properties"]["currency"]["$ref"],
        "#/$defs/iso4217Currency"
    );
    let mut facts = MemoryFacts::default();
    let mut p = package(&mut facts, false);
    for currency in ["USD", "JPY", "XCG", "ZWG", "ZZZ", "AAA", "XXX", "XTS"] {
        let mut r = report(HIGH, "a", "call", INPUT, "1", "0.03");
        r.observation.cost.as_mut().unwrap().currency = currency.into();
        if ["ZZZ", "AAA", "XXX", "XTS"].contains(&currency) {
            let failure = p.admit(r).unwrap_err();
            assert_eq!(
                (failure.code.as_str(), failure.field.as_deref()),
                ("usage_cost_invalid", Some("cost.currency"))
            );
        } else {
            crate::canonicalize_bound_observation(r).unwrap();
        }
    }
    for unit in ["currency", "USD"] {
        let mut r = observation(HIGH, unit, "scope-1", "1", None);
        r.observation.metrics.insert(
            COST.into(),
            MetricValue::reported("0.03", unit, Temporality::Delta),
        );
        p.admit(r).unwrap();
    }
}

#[test]
fn exact_decimal_boundary_checks_both_amounts_without_rounding() {
    let max = "999999999999999999999999999.999999999";
    for (text, ok) in [
        (max.to_owned(), true),
        (format!("-{max}"), true),
        ("9".repeat(28), false),
        ("0.1234567890".into(), false),
    ] {
        for cost in [false, true] {
            let mut r = report(HIGH, "obs", "call", INPUT, "1", "0.07");
            if cost {
                r.observation.cost.as_mut().unwrap().amount = Some(text.clone());
            } else {
                r.observation.metrics.get_mut(INPUT).unwrap().value = Some(text.clone());
            }
            assert_eq!(
                crate::canonicalize_bound_observation(r).is_ok(),
                ok,
                "cost={cost} text={text}"
            );
        }
    }
}
