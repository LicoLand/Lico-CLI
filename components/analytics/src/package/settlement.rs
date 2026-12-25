use super::*;
use crate::boundary::instant;
use crate::correlation::cost_metric;
use crate::metrics::Aggregate;
use lico_extension_contracts::usage::{
    ExactNumber, Quality, SeriesOrigin, Temporality, cumulative_delta,
};
use time::OffsetDateTime;
use token_usage_detector::binding::BoundObservationKey;
use token_usage_detector::describe::Aggregation;

pub(super) struct Provenance {
    pub keys: BTreeSet<BoundObservationKey>,
    pub measurement: Option<String>,
}

pub(super) struct Sample {
    pub authoritative: Box<BoundObservation>,
    pub provenance: Provenance,
    pub value: MetricValue,
    pub recordable: bool,
    pub eligible: bool,
}

#[derive(Default)]
pub(super) struct SettlementView {
    pub samples: Vec<Sample>,
    pub disputed_keys: BTreeSet<BoundObservationKey>,
    pub disputed_measurements: BTreeSet<String>,
}

fn is_unanchored_counter(bound: &BoundObservation, metric: &str) -> bool {
    bound.observation.interval_start.is_none()
        && bound
            .observation
            .metrics
            .get(metric)
            .is_some_and(|v| v.temporality == Temporality::Cumulative)
}

fn project_step(
    value: &mut MetricValue,
    previous: &MetricValue,
    origin: &SeriesOrigin,
    anchored_unknown: bool,
) -> Result<bool, ApplicationFailure> {
    let delta = cumulative_delta(previous, origin, value, origin);
    value.temporality = Temporality::Delta;
    match delta {
        Ok(delta) => {
            value.value = Some(delta.to_canonical_string());
            if previous.quality == Quality::Estimated {
                value.quality = Quality::Estimated;
            }
            Ok(true)
        }
        Err(error)
            if matches!(
                error.code.as_str(),
                "usage_metric_unknown" | "usage_cumulative_regressed" | "usage_unit_mismatch"
            ) =>
        {
            value.value = None;
            value.quality = Quality::Unknown;
            Ok(anchored_unknown)
        }
        Err(error) => Err(usage_failure(error)),
    }
}

#[derive(Default)]
struct UnanchoredSteps {
    projected: BTreeSet<BoundObservationKey>,
    nonrecordable: BTreeSet<BoundObservationKey>,
}

impl UnanchoredSteps {
    fn track(&mut self, key: BoundObservationKey, recordable: bool) {
        if !recordable {
            self.nonrecordable.insert(key.clone());
        }
        self.projected.insert(key);
    }
}

fn economic_outcomes(
    scope: &str,
    metric: &str,
    group: &[&BoundObservation],
    policy: &CorrelationPolicy,
    local: &mut UnanchoredSteps,
) -> Result<Vec<Reconciliation>, ApplicationFailure> {
    if !group.iter().any(|b| is_unanchored_counter(b, metric)) {
        return Ok(settle_group(scope, metric, group, policy));
    }

    let mut sources: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for &bound in group {
        sources.entry(bound.source_ref()).or_default().push(bound);
    }
    let mut projected = Vec::with_capacity(group.len());
    for source in sources.values() {
        let mut counters = Vec::new();
        for outcome in settle_group(scope, metric, source, policy) {
            match outcome {
                Reconciliation::Settled {
                    authoritative,
                    corroborating,
                    ..
                } => {
                    if is_unanchored_counter(&authoritative, metric) {
                        counters.push((
                            instant(&authoritative.observation.observed_at, "observedAt")?,
                            *authoritative,
                            Some(corroborating),
                        ));
                    } else {
                        projected.push(*authoritative);
                        projected.extend(corroborating);
                    }
                }
                Reconciliation::Ambiguous { candidates, .. } => {
                    let highest = candidates.iter().map(BoundObservation::revision).max();
                    for b in candidates {
                        if Some(b.revision()) == highest && is_unanchored_counter(&b, metric) {
                            counters.push((
                                instant(&b.observation.observed_at, "observedAt")?,
                                b,
                                None,
                            ));
                        } else {
                            projected.push(b);
                        }
                    }
                }
            }
        }

        counters.sort_by(|(ta, a, _), (tb, b, _)| {
            ta.cmp(tb).then_with(|| {
                a.observation
                    .observation_id
                    .cmp(&b.observation.observation_id)
            })
        });
        let mut baselines = BTreeMap::new();
        for (_, mut bound, siblings) in counters {
            let series = bound.binding.source_epoch.clone();
            let origin = SeriesOrigin::of(&bound.observation, metric);
            let key = bound.key();
            let revision = bound.revision();
            let raw = bound
                .observation
                .metrics
                .get_mut(metric)
                .expect("cumulative metric");
            let Some(mut siblings) = siblings else {
                // Keep the conflicting reports for correlation, but neither is a known predecessor.
                baselines.insert(
                    series,
                    MetricValue::unknown(&raw.unit, Temporality::Cumulative),
                );
                projected.push(bound);
                continue;
            };
            let Some(previous) = baselines.insert(series, raw.clone()) else {
                continue;
            };
            let recordable = project_step(raw, &previous, &origin, false)?;
            local.track(key, recordable);
            // Equal-revision duplicates represent the same counter step, not more observations in time.
            for other in siblings.iter_mut().filter(|b| b.revision() == revision) {
                other
                    .observation
                    .metrics
                    .insert(metric.to_owned(), raw.clone());
                local.track(other.key(), recordable);
            }
            projected.push(bound);
            projected.extend(siblings);
        }
    }
    Ok(settle_group(
        scope,
        metric,
        &projected.iter().collect::<Vec<_>>(),
        policy,
    ))
}

struct AnchoredCounter {
    running: MetricValue,
    last_checkpoint: Option<OffsetDateTime>,
}

impl AnchoredCounter {
    fn advance(&mut self, step: &MetricValue) -> Result<(), ApplicationFailure> {
        if self.running.unit == step.unit
            && let (Some(total), Some(delta)) = (self.running.exact(), step.exact())
        {
            self.running.value = Some(
                total
                    .checked_add(delta)
                    .ok_or_else(|| refusal("usage_decimal_overflow").with_field("value"))?
                    .to_canonical_string(),
            );
            if step.quality != Quality::Reported {
                self.running.quality = Quality::Estimated;
            }
        } else {
            self.running = MetricValue::unknown(&self.running.unit, Temporality::Cumulative);
        }
        Ok(())
    }

    fn checkpoint(
        &mut self,
        time: OffsetDateTime,
        value: &mut MetricValue,
        origin: &SeriesOrigin,
        disputed: bool,
    ) -> Result<bool, ApplicationFailure> {
        let mut previous = std::mem::replace(&mut self.running, value.clone());
        if disputed {
            previous = MetricValue::unknown(&value.unit, Temporality::Cumulative);
        }
        let first = self.last_checkpoint.replace(time).is_none();
        let anchored_unknown = first && value.value.is_none() && previous.value.is_some();
        project_step(value, &previous, origin, anchored_unknown)
    }
}

fn interval_start(bound: &BoundObservation) -> Result<Option<OffsetDateTime>, ApplicationFailure> {
    bound
        .observation
        .interval_start
        .as_deref()
        .map(|s| instant(s, "intervalStart"))
        .transpose()
}

type Origins = BTreeMap<String, BTreeMap<OffsetDateTime, usize>>;

#[derive(Default)]
struct CounterClasses {
    origins: Origins,
    parent: Vec<usize>,
}

impl CounterClasses {
    fn id(&mut self, epoch: &str, start: OffsetDateTime) -> usize {
        *self
            .origins
            .entry(epoch.to_owned())
            .or_default()
            .entry(start)
            .or_insert_with(|| {
                let id = self.parent.len();
                self.parent.push(id);
                id
            })
    }

    fn representative(&mut self, mut id: usize) -> usize {
        while self.parent[id] != id {
            self.parent[id] = self.parent[self.parent[id]];
            id = self.parent[id];
        }
        id
    }

    fn link(&mut self, counter: usize, peer: usize) {
        let peer = self.representative(peer);
        self.parent[peer] = self.representative(counter);
    }

    fn into_history(
        mut self,
        disputes: &BTreeMap<String, BTreeSet<OffsetDateTime>>,
    ) -> CounterHistory<'_> {
        let mut history = CounterHistory {
            origins: std::mem::take(&mut self.origins),
            ..Default::default()
        };
        for (epoch, starts) in &mut history.origins {
            let times = disputes.get(epoch);
            for class in starts.values_mut() {
                *class = self.representative(*class);
                if let Some(times) = times {
                    history.disputes.entry(*class).or_default().push(times);
                }
            }
        }
        history
    }
}

fn same_exact_amount(a: &MetricValue, b: &MetricValue) -> bool {
    // ExactNumber's derived equality includes scale; subtraction aligns scales without rounding.
    a.exact()
        .zip(b.exact())
        .and_then(|(a, b)| a.checked_sub(b))
        .is_some_and(|d| d.mantissa() == 0)
}

struct PeerReading {
    epoch: String,
    time: OffsetDateTime,
    start: Option<OffsetDateTime>,
    value: MetricValue,
}

struct TimedSample {
    time: OffsetDateTime,
    start: Option<OffsetDateTime>,
    peers: Vec<PeerReading>,
    sample: Sample,
    covered: BTreeSet<usize>,
    advances_left: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Reporter {
    Authoritative,
    Peer(usize),
}

struct ReportRef<'a> {
    epoch: &'a str,
    time: OffsetDateTime,
    start: Option<OffsetDateTime>,
    value: &'a MetricValue,
}

impl TimedSample {
    fn report(&self, reporter: Reporter) -> ReportRef<'_> {
        match reporter {
            Reporter::Authoritative => ReportRef {
                epoch: &self.sample.authoritative.binding.source_epoch,
                time: self.time,
                start: self.start,
                value: &self.sample.value,
            },
            Reporter::Peer(i) => {
                let p = &self.peers[i];
                ReportRef {
                    epoch: &p.epoch,
                    time: p.time,
                    start: p.start,
                    value: &p.value,
                }
            }
        }
    }
}

enum CounterAction {
    Checkpoint(usize),
    Advance {
        through: OffsetDateTime,
        step: Reporter,
    },
}

struct CounterEvent {
    time: OffsetDateTime,
    entry: usize,
    reporter: Reporter,
    action: CounterAction,
}

#[derive(Default)]
struct CounterHistory<'a> {
    origins: Origins,
    counters: BTreeMap<usize, AnchoredCounter>,
    disputes: BTreeMap<usize, Vec<&'a BTreeSet<OffsetDateTime>>>,
}

impl CounterHistory<'_> {
    fn schedule(
        &self,
        i: usize,
        entry: &mut TimedSample,
        projected: bool,
        events: &mut Vec<CounterEvent>,
    ) {
        use Reporter::{Authoritative, Peer};
        let mut checkpoints = BTreeMap::new();
        let mode = entry.sample.value.temporality;
        for reporter in std::iter::once(Authoritative).chain((0..entry.peers.len()).map(Peer)) {
            let ReportRef {
                epoch,
                time,
                start,
                value,
            } = entry.report(reporter);
            if value.temporality == Temporality::Cumulative
                && let Some(start) = start
            {
                let class = self.origins[epoch][&start];
                // A linked measurement has one checkpoint: use the preferred reading at the first witness's time.
                let (at, _) = checkpoints.entry(class).or_insert((time, reporter));
                *at = (*at).min(time);
            }
            let (step, delta_start) = match mode {
                Temporality::Delta if !projected => (Authoritative, entry.start),
                Temporality::Cumulative if value.temporality == Temporality::Delta => {
                    (reporter, start)
                }
                _ => continue,
            };
            if self.origins.contains_key(epoch) {
                let through = delta_start.unwrap_or(time).min(time);
                events.push(CounterEvent {
                    time,
                    entry: i,
                    reporter,
                    action: CounterAction::Advance { through, step },
                });
                entry.advances_left += 1;
            }
        }
        for (class, (time, reporter)) in checkpoints {
            // Even a later checkpoint already includes this call; a delta must never also advance its class.
            if entry.advances_left > 0 {
                entry.covered.insert(class);
            }
            events.push(CounterEvent {
                time,
                entry: i,
                reporter,
                action: CounterAction::Checkpoint(class),
            });
        }
    }

    fn checkpoint(
        &mut self,
        entry: &mut TimedSample,
        class: usize,
        time: OffsetDateTime,
        metric: &str,
    ) -> Result<(), ApplicationFailure> {
        let start = entry.start.expect("anchored checkpoint");
        let state = self.counters.get_mut(&class).expect("seeded origin");
        let since = state.last_checkpoint.unwrap_or(start).max(start);
        let disputed = self
            .disputes
            .get(&class)
            .into_iter()
            .flatten()
            .any(|times| {
                times
                    .range(..=time)
                    .next_back()
                    .is_some_and(|&t| t >= since)
            });
        let origin = SeriesOrigin::of(&entry.sample.authoritative.observation, metric);
        entry.sample.recordable =
            state.checkpoint(time, &mut entry.sample.value, &origin, disputed)?;
        Ok(())
    }

    fn replay(
        &mut self,
        settled: &mut [TimedSample],
        metric: &str,
        local: &UnanchoredSteps,
    ) -> Result<(), ApplicationFailure> {
        let mut events = Vec::new();
        for (i, entry) in settled.iter_mut().enumerate() {
            if entry.sample.eligible && !self.origins.is_empty() {
                self.schedule(
                    i,
                    entry,
                    local.projected.contains(&entry.sample.authoritative.key()),
                    &mut events,
                );
            }
        }
        events.sort_by_key(|e| (e.time, e.reporter == Reporter::Authoritative, e.entry));
        // A delta can precede the first checkpoint for its origin.
        for e in &events {
            if let CounterAction::Checkpoint(class) = e.action {
                self.counters
                    .entry(class)
                    .or_insert_with(|| AnchoredCounter {
                        running: MetricValue::reported(
                            "0",
                            &settled[e.entry].report(e.reporter).value.unit,
                            Temporality::Cumulative,
                        ),
                        last_checkpoint: None,
                    });
            }
        }
        for e in events {
            let entry = &mut settled[e.entry];
            match e.action {
                CounterAction::Checkpoint(class) => match e.reporter {
                    Reporter::Authoritative => self.checkpoint(entry, class, e.time, metric)?,
                    Reporter::Peer(i) => {
                        let state = self.counters.get_mut(&class).expect("seeded origin");
                        state.running.clone_from(&entry.peers[i].value);
                        state.last_checkpoint = Some(e.time);
                    }
                },
                CounterAction::Advance { through, step } => {
                    entry.advances_left -= 1;
                    let mut covered = std::mem::take(&mut entry.covered);
                    let epoch = entry.report(e.reporter).epoch;
                    let value = entry.report(step).value;
                    for (_, &class) in self.origins[epoch].range(..=through) {
                        let apply = if entry.advances_left == 0 {
                            !covered.contains(&class)
                        } else {
                            covered.insert(class)
                        };
                        if apply {
                            self.counters
                                .get_mut(&class)
                                .expect("seeded origin")
                                .advance(value)?;
                        }
                    }
                    if entry.advances_left > 0 {
                        entry.covered = covered;
                    }
                }
            }
        }
        Ok(())
    }
}

impl SettlementView {
    pub fn derive(
        scope: &str,
        metric: &str,
        group: &[&BoundObservation],
        policy: &CorrelationPolicy,
        eligible: impl Fn(&str) -> bool,
    ) -> Result<Self, ApplicationFailure> {
        let mut local = UnanchoredSteps::default();
        let outcomes = economic_outcomes(scope, metric, group, policy, &mut local)?;
        let mut view = Self::default();
        let mut settled = Vec::new();
        let mut classes = CounterClasses::default();
        let mut disputes: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for outcome in outcomes {
            match outcome {
                Reconciliation::Ambiguous { candidates, .. } => {
                    for bound in candidates {
                        if eligible(bound.source_ref()) {
                            disputes
                                .entry(bound.binding.source_epoch.clone())
                                .or_default()
                                .insert(instant(&bound.observation.observed_at, "observedAt")?);
                        }
                        view.disputed_keys.insert(bound.key());
                        view.disputed_measurements.extend(bound.measurement_ref);
                    }
                }
                Reconciliation::Settled {
                    authoritative,
                    corroborating,
                    ..
                } => {
                    let time = instant(&authoritative.observation.observed_at, "observedAt")?;
                    let start = interval_start(&authoritative)?;
                    let value = reading(&authoritative, metric)
                        .expect("settled metric")
                        .into_owned();
                    let key = authoritative.key();
                    let recordable = !local.nonrecordable.contains(&key);
                    let mut provenance = Provenance {
                        keys: BTreeSet::from([key]),
                        measurement: authoritative.measurement_ref.clone(),
                    };
                    let winner_eligible = eligible(authoritative.source_ref());
                    let epoch = &authoritative.binding.source_epoch;
                    let origin = start
                        .filter(|_| winner_eligible && value.temporality == Temporality::Cumulative)
                        .map(|s| (s, classes.id(epoch, s)));
                    let mut peers = Vec::new();
                    // Corroborators are grouped by ranked source, newest revision first.
                    // Superseded reports remain provenance, not counter checkpoints.
                    for source in corroborating.chunk_by(|a, b| a.source_ref() == b.source_ref()) {
                        let b = &source[0];
                        if !eligible(b.source_ref()) {
                            continue;
                        }
                        provenance
                            .keys
                            .extend(source.iter().map(BoundObservation::key));
                        if provenance.measurement.is_none() {
                            provenance.measurement =
                                source.iter().find_map(|b| b.measurement_ref.clone());
                        }
                        let peer = &b.binding.source_epoch;
                        if !winner_eligible
                            || b.source_ref() == authoritative.source_ref()
                            || (value.temporality == Temporality::Cumulative
                                && local.projected.contains(&b.key()))
                        {
                            continue;
                        }
                        let other = reading(b, metric).expect("corroborating metric");
                        if source[1..]
                            .iter()
                            .take_while(|p| p.revision() == b.revision())
                            .any(|p| reading(p, metric).as_deref() != Some(other.as_ref()))
                        {
                            continue;
                        }
                        let peer_start = interval_start(b)?;
                        if other.temporality == Temporality::Cumulative
                            && let Some(s) = peer_start
                        {
                            let peer_class = classes.id(peer, s);
                            if let Some((start, class)) = origin
                                && peer_class != class
                                && s == start
                                && other.unit == value.unit
                                && same_exact_amount(&value, &other)
                            {
                                classes.link(class, peer_class);
                            }
                        }
                        peers.push(PeerReading {
                            epoch: peer.clone(),
                            time: instant(&b.observation.observed_at, "observedAt")?,
                            start: peer_start,
                            value: other.into_owned(),
                        });
                    }
                    settled.push(TimedSample {
                        time,
                        start,
                        peers,
                        covered: BTreeSet::new(),
                        advances_left: 0,
                        sample: Sample {
                            authoritative,
                            provenance,
                            value,
                            recordable,
                            eligible: winner_eligible,
                        },
                    });
                }
            }
        }
        settled.sort_by(|a, b| {
            let order = a.time.cmp(&b.time);
            let (a, b) = (&a.sample.authoritative, &b.sample.authoritative);
            order
                .then_with(|| {
                    a.observation
                        .observation_id
                        .cmp(&b.observation.observation_id)
                })
                .then_with(|| a.source_ref().cmp(b.source_ref()))
        });

        // A later corroboration can link earlier steps or disputes, so resolve classes before replay.
        let mut anchored = classes.into_history(&disputes);
        anchored.replay(&mut settled, metric, &local)?;
        view.samples
            .extend(settled.into_iter().map(|entry| entry.sample));
        Ok(view)
    }

    pub fn aggregate(
        self,
        metric: &str,
        catalog: &MetricCatalog,
    ) -> Result<Option<MetricValue>, ApplicationFailure> {
        if !self.disputed_keys.is_empty() || self.samples.is_empty() {
            return Ok(None);
        }
        let readings: Vec<_> = self.samples.into_iter().map(|s| s.value).collect();
        let mut first = readings[0].clone();
        if readings.len() == 1 {
            return Ok(Some(first));
        }
        if metric == cost_metric() {
            if readings
                .iter()
                .any(|v| v.unit != first.unit || v.unit == "currency")
            {
                return Ok(None);
            }
            let mut total: Option<ExactNumber> = None;
            for n in readings.iter().filter_map(MetricValue::exact) {
                total = Some(match total {
                    None => n,
                    Some(t) => t
                        .checked_add(n)
                        .ok_or_else(|| refusal("usage_decimal_overflow").with_field("value"))?,
                });
            }
            first.value = total.map(|n| n.to_canonical_string());
        } else {
            if catalog
                .definition(metric)
                .is_none_or(|d| d.aggregation == Aggregation::Quantile)
            {
                return Ok(None);
            }
            first.value = match catalog.aggregate(metric, &readings)? {
                Aggregate::Value { total, .. } => Some(total),
                Aggregate::Unknown { .. } => None,
            };
        }
        first.quality = if first.value.is_none() {
            Quality::Unknown
        } else if readings.iter().any(|v| v.quality != Quality::Reported) {
            Quality::Estimated
        } else {
            Quality::Reported
        };
        Ok(Some(first))
    }
}
