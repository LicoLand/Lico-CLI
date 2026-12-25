//! The analytics package: admission, reconciliation, panels and uninstall.
//!
//! This is where the pieces meet, and where the two acceptance rules are
//! enforced end to end:
//!
//! - **One call settles once.** [`AnalyticsPackage::admit`] ingests an
//!   observation into the index, reconciles its scope and metric, and records at
//!   most one fact per measurement through the core port. A second source
//!   reporting the same call is either the authoritative report of the same fact
//!   (an update) or corroboration; a conflict without a host-issued measurement
//!   or an explicit priority is [`Admission::Ambiguous`] and records nothing.
//! - **Uninstall releases the package, not the history.** The package borrows
//!   the core facts; [`AnalyticsPackage::begin_uninstall`] stops new admission
//!   and releases panels, prepared values and scrapers, and
//!   [`AnalyticsPackage::complete_uninstall`] drops the index once in-flight
//!   reads have drained. The facts are not the package's to delete.
//!
//! Nothing here starts a collector on its own: a scraper exists only for a
//! source the host configured while the package is active, and activation itself
//! is refused when the capability is not installed or not enabled, so an
//! installation without the analytics package has no collector to start.

use lico_extension_contracts::deployment::{CapabilityAvailability, PackageFacts, availability};
use lico_extension_contracts::usage::{MetricValue, UsageOperation};
use lico_extension_contracts::{ApplicationFailure, RecoveryAction};
use std::collections::{BTreeMap, BTreeSet};
use token_usage_detector::binding::{BoundObservation, SourceBinding};
use token_usage_detector::collection::{Cursor, QueryPage as DetectorPage, QueryRequest};

use self::settlement::{Provenance, SettlementView};
use crate::correlation::{
    CorrelationPolicy, Reconciliation, reading, reconcile_canonical, series_ids, settle_group,
};
mod settlement;

use crate::facts::{CoreUsageFacts, FactOutcome, FactReceipt, MeteringFact};
use crate::index::{IngestOutcome, ObservationIndex};
use crate::metrics::MetricCatalog;
use crate::panels::PanelRegistry;
use crate::policy::AuthorityPolicy;
use crate::{QueryPage, canonical_metric_id, refusal, refusal_with, usage_failure};

/// The capability this package provides.
pub const CAPABILITY: &str = "analytics.v1";

/// How far along the package is.
///
/// The states and the events that move between them are the package's own
/// declaration in `resources/state-machines/package.json`, compiled by
/// `build.rs`; this alias is what lets the rest of the module name them.
pub use crate::state_machine::analytics_package::State as PackageState;

impl PackageState {
    /// The wire name of this state, as the declaration spells it.
    pub const fn id(self) -> &'static str {
        self.as_str()
    }
}

/// What the host configured when it activated the package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnalyticsConfig {
    /// Which sources may settle, and which may only be displayed.
    pub authority: AuthorityPolicy,
    /// How several reports of one call are believed, when the host has a
    /// priority at all.
    pub correlation: CorrelationPolicy,
    /// The registry generation the package's contributions belong to.
    pub generation: u64,
}

impl AnalyticsConfig {
    pub fn new(
        authority: AuthorityPolicy,
        correlation: CorrelationPolicy,
        generation: u64,
    ) -> Self {
        Self {
            authority,
            correlation,
            generation,
        }
    }
}

/// What one admission did.
#[derive(Clone, Debug, PartialEq)]
pub enum Admission {
    /// A fact was recorded or corrected in the core ledger.
    Recorded(FactReceipt),
    /// The observation was admitted for display only: this source may not
    /// settle.
    DisplayOnly,
    /// Admitted as corroboration of a measurement another source settled.
    Corroborating,
    /// Admitted, but the reports cannot be attributed to one measurement or to
    /// distinct ones. Nothing was recorded.
    Ambiguous,
    /// The observation was withdrawn. The receipt is the fact withdrawal when
    /// there was a fact to withdraw.
    Retracted(FactReceipt),
    /// A replay or an older revision: nothing changed.
    Stale,
}

/// One ticket for an in-flight read, so uninstall can drain instead of cutting
/// a caller off mid-page.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadTicket {
    pub id: u64,
}

/// What uninstall released.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UninstallReport {
    pub state: PackageState,
    /// Contributions withdrawn from the registry.
    pub withdrawn_contributions: Vec<String>,
    /// Prepared values dropped.
    pub dropped_prepared: usize,
    /// Index entries dropped at completion.
    pub dropped_observations: usize,
    /// Host-configured source bindings released.
    pub released_sources: Vec<String>,
    /// Scrapers stopped.
    pub released_scrapers: Vec<String>,
    /// Always `true`: the metering facts belong to the core and are never the
    /// package's to remove. The field exists so the claim is in the report the
    /// user can read, not only in a comment.
    pub facts_preserved: bool,
}

/// What reconciling one scope and metric produced.
#[derive(Clone, Debug, PartialEq)]
enum GroupOutcome {
    Recorded {
        receipt: FactReceipt,
        authoritative_is_ingested: bool,
    },
    /// The measurement this observation belonged to no longer exists, so the
    /// fact it had was withdrawn.
    Withdrawn(FactReceipt),
    DisplayOnly,
    Ambiguous,
    Empty,
}

/// The optional analytics package.
///
/// The core facts are borrowed, never owned: dropping every surface of this
/// package leaves the ledger exactly where it was.
pub struct AnalyticsPackage<'a, F: CoreUsageFacts> {
    state: PackageState,
    facts: &'a mut F,
    authority: AuthorityPolicy,
    correlation: CorrelationPolicy,
    catalog: MetricCatalog,
    index: ObservationIndex,
    panels: PanelRegistry,
    sources: BTreeMap<String, SourceBinding>,
    recorded: BTreeMap<(String, String), BTreeMap<String, Provenance>>,
    open_reads: BTreeSet<u64>,
    next_read: u64,
    scrapers: BTreeSet<String>,
    collection_attempts: u64,
}

impl<F: CoreUsageFacts> std::fmt::Debug for AnalyticsPackage<'_, F> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AnalyticsPackage")
            .field("state", &self.state)
            .field("observations", &self.index.len())
            .field("sources", &self.sources.len())
            .field("open_reads", &self.open_reads.len())
            .field("scrapers", &self.scrapers.len())
            .finish_non_exhaustive()
    }
}

impl<'a, F: CoreUsageFacts> AnalyticsPackage<'a, F> {
    /// What a client shows where capabilities are listed.
    pub fn capability_state(package_facts: PackageFacts) -> CapabilityAvailability {
        availability(CAPABILITY, package_facts)
    }

    /// Activate the package, refusing when the capability is not served.
    ///
    /// The refusal is the contract's unavailable-capability vocabulary with an
    /// actionable recovery, and it is returned before anything is constructed:
    /// a client without this package has no index, no panel registry and no
    /// scraper, because there is nothing to construct.
    pub fn activate(
        facts: &'a mut F,
        package_facts: PackageFacts,
        config: AnalyticsConfig,
    ) -> Result<Self, ApplicationFailure> {
        package_facts.validate()?;
        let availability = availability(CAPABILITY, package_facts);
        if let Some(failure) = availability.refusal(CAPABILITY) {
            return Err(failure);
        }
        let state = crate::state_machine::analytics_package::transition(
            crate::state_machine::analytics_package::INITIAL,
            crate::state_machine::analytics_package::Event::Activate,
        )
        .expect("the package configuration activates from its initial state");
        Ok(Self {
            state,
            facts,
            authority: config.authority,
            correlation: config.correlation,
            catalog: MetricCatalog::with_general(),
            index: ObservationIndex::new(),
            panels: PanelRegistry::new(config.generation),
            sources: BTreeMap::new(),
            recorded: BTreeMap::new(),
            open_reads: BTreeSet::new(),
            next_read: 1,
            scrapers: BTreeSet::new(),
            collection_attempts: 0,
        })
    }

    pub fn state(&self) -> PackageState {
        self.state
    }

    pub fn catalog(&self) -> &MetricCatalog {
        &self.catalog
    }

    pub fn catalog_mut(&mut self) -> &mut MetricCatalog {
        &mut self.catalog
    }

    pub fn panels(&self) -> &PanelRegistry {
        &self.panels
    }

    pub fn panels_mut(&mut self) -> &mut PanelRegistry {
        &mut self.panels
    }

    pub fn index(&self) -> &ObservationIndex {
        &self.index
    }

    /// The core port, for surfaces that read facts while the package is active.
    ///
    /// It is a borrow: the ledger outlives every surface of this package.
    pub fn facts(&self) -> &F {
        self.facts
    }

    pub fn collection_attempts(&self) -> u64 {
        self.collection_attempts
    }

    pub fn scrapers(&self) -> usize {
        self.scrapers.len()
    }

    /// Configure a source the host has bound and decided about.
    pub fn configure_source(
        &mut self,
        binding: SourceBinding,
        settlement: bool,
    ) -> Result<(), ApplicationFailure> {
        self.require_active()?;
        self.authority.grant(binding.source_ref.clone(), settlement);
        self.sources.insert(binding.source_ref.clone(), binding);
        Ok(())
    }

    /// Admit one bound observation.
    pub fn admit(&mut self, bound: BoundObservation) -> Result<Admission, ApplicationFailure> {
        self.require_active()?;
        if !self.authority.admits(bound.source_ref()) {
            return Err(self.authority.refusal(bound.source_ref()));
        }
        let bound = crate::canonicalize_bound_observation(bound)?;
        for (metric, reading) in &bound.observation.metrics {
            if let Some(definition) = self.catalog.definition(metric)
                && metric != crate::correlation::cost_metric()
                && reading.unit != definition.unit
            {
                return Err(refusal("usage_unit_mismatch").with_field("unit"));
            }
        }
        let key = bound.key();
        let is_retract = bound.observation.operation == UsageOperation::Retract;
        let groups: BTreeSet<_> = self
            .index
            .get(&key)
            .into_iter()
            .chain([&bound])
            .flat_map(|b| series_ids(b).map(|metric| (b.scope_ref().to_owned(), metric.to_owned())))
            .collect();
        let outcome = self.index.ingest_canonical(bound);
        if matches!(
            outcome,
            IngestOutcome::Stale | IngestOutcome::AlreadyRetracted
        ) {
            return Ok(Admission::Stale);
        }

        let mut recorded: Option<FactReceipt> = None;
        let mut withdrawn: Option<FactReceipt> = None;
        let mut ingested_is_authoritative = false;
        let mut display_only = false;
        let mut ambiguous = false;
        for (scope, metric) in &groups {
            match self.apply_reconciliation(scope, metric, &key)? {
                GroupOutcome::Recorded {
                    receipt,
                    authoritative_is_ingested,
                } => {
                    recorded = Some(receipt);
                    ingested_is_authoritative |= authoritative_is_ingested;
                }
                GroupOutcome::Withdrawn(receipt) => withdrawn = Some(receipt),
                GroupOutcome::DisplayOnly => display_only = true,
                GroupOutcome::Ambiguous => ambiguous = true,
                GroupOutcome::Empty => {}
            }
        }

        if is_retract {
            return Ok(Admission::Retracted(withdrawn.or(recorded).unwrap_or(
                FactReceipt {
                    fact_id: String::new(),
                    outcome: FactOutcome::UnknownFact,
                },
            )));
        }
        if ambiguous {
            return Ok(Admission::Ambiguous);
        }
        match recorded {
            Some(receipt) if ingested_is_authoritative => Ok(Admission::Recorded(receipt)),
            _ if display_only => Ok(Admission::DisplayOnly),
            _ => Ok(Admission::Corroborating),
        }
    }

    /// Reconcile a scope, read-only, for display and diagnostics.
    pub fn reconcile(&self, scope_ref: &str) -> Vec<Reconciliation> {
        let observations = self
            .index
            .observations()
            .filter(|bound| bound.scope_ref() == scope_ref);
        reconcile_canonical(observations, &self.correlation)
    }

    /// Prepare one mounted panel from what the index already holds.
    ///
    /// The value comes from the settled report of each declared series, or from
    /// the single source that reported it. A series that is ambiguous or absent
    /// is prepared as unknown: a panel never picks a candidate out of a conflict
    /// and never draws a missing reading as zero. Nothing is read from a source
    /// and nothing is scraped, so a redraw costs a redraw.
    pub fn prepare_panel(
        &mut self,
        contribution_id: &str,
        scope_ref: &str,
    ) -> Result<(), ApplicationFailure> {
        self.require_active()?;
        let Some(contribution) = self.panels.mounted(contribution_id).cloned() else {
            return Err(refusal("analytics_panel_not_mounted").with_field("contributionId"));
        };
        let mut readings: BTreeMap<String, MetricValue> = BTreeMap::new();
        let metrics: BTreeSet<&str> = contribution
            .series
            .iter()
            .map(|series| canonical_metric_id(&series.metric))
            .collect();
        for metric in metrics {
            let group = self.index.observations_for(scope_ref, metric);
            let view =
                SettlementView::derive(scope_ref, metric, &group, &self.correlation, |_| true)?;
            if let Some(value) = view.aggregate(metric, &self.catalog)? {
                readings.insert(metric.to_owned(), value);
            }
        }
        let value = crate::panels::PreparedPanelValue::from_readings(
            &contribution,
            self.panels.generation(),
            &readings,
        );
        self.panels.install_prepared(value)
    }

    /// Read one bounded page of a source's observations, by cursor.
    ///
    /// This is a host-driven read of what the index already holds. It is not a
    /// scrape: no source is contacted, and the call is counted nowhere.
    pub fn pull(
        &mut self,
        source_ref: &str,
        request: &QueryRequest,
    ) -> Result<QueryPage, ApplicationFailure> {
        self.require_readable()?;
        let Some(binding) = self.sources.get(source_ref).cloned() else {
            return Err(self.authority.refusal(source_ref));
        };
        request.validate().map_err(usage_failure)?;
        if !binding.authorizes_scope(&request.scope_ref) {
            return Err(refusal("usage_scope_not_authorized").with_field("scopeRef"));
        }
        let start = match &request.cursor {
            None => 0usize,
            Some(text) => {
                let cursor = Cursor::parse(text).map_err(usage_failure)?;
                cursor
                    .check_epoch(&binding.source_epoch)
                    .map_err(usage_failure)?;
                cursor.sequence() as usize
            }
        };
        let mut observations: Vec<&BoundObservation> = self
            .index
            .observations()
            .filter(|bound| {
                bound.source_ref() == source_ref && bound.scope_ref() == request.scope_ref
            })
            .collect();
        observations.sort_by_key(|bound| bound.key());
        let end = start
            .saturating_add(request.limit as usize)
            .min(observations.len());
        let page = if start >= observations.len() {
            DetectorPage::empty(&binding.source_epoch, &request.scope_ref)
        } else {
            let next_cursor = if end < observations.len() {
                Some(
                    Cursor::new(&binding.source_epoch, end as u64)
                        .map_err(usage_failure)?
                        .encode(),
                )
            } else {
                None
            };
            DetectorPage {
                source_epoch: binding.source_epoch.clone(),
                scope_ref: request.scope_ref.clone(),
                observations: observations[start..end]
                    .iter()
                    .map(|bound| bound.observation.clone())
                    .collect(),
                has_more: next_cursor.is_some(),
                next_cursor,
            }
        };
        page.validate().map_err(usage_failure)?;
        Ok(QueryPage(page))
    }

    /// Start a collector for one configured source.
    ///
    /// A collector exists only here: not installing the package means this
    /// method does not exist to call, and activating it with no configured
    /// source means there is nothing to collect.
    pub fn start_scraper(&mut self, source_ref: &str) -> Result<(), ApplicationFailure> {
        self.require_active()?;
        if !self.sources.contains_key(source_ref) {
            return Err(self.authority.refusal(source_ref));
        }
        if self.scrapers.insert(source_ref.to_owned()) {
            self.collection_attempts += 1;
        }
        Ok(())
    }

    /// Begin an in-flight read that uninstall must drain rather than cut off.
    pub fn begin_read(&mut self) -> Result<ReadTicket, ApplicationFailure> {
        self.require_readable()?;
        let ticket = ReadTicket { id: self.next_read };
        self.next_read += 1;
        self.open_reads.insert(ticket.id);
        Ok(ticket)
    }

    pub fn finish_read(&mut self, ticket: ReadTicket) {
        self.open_reads.remove(&ticket.id);
    }

    pub fn open_reads(&self) -> usize {
        self.open_reads.len()
    }

    /// Stop new admission and release everything the package can release now.
    ///
    /// The facts are untouched: they are the core's. If reads are still in
    /// flight the package stays [`PackageState::Draining`] and
    /// [`Self::complete_uninstall`] finishes once they are done.
    pub fn begin_uninstall(&mut self) -> Result<UninstallReport, ApplicationFailure> {
        self.state = crate::state_machine::analytics_package::transition(
            self.state,
            crate::state_machine::analytics_package::Event::BeginUninstall,
        )
        .ok_or_else(|| self.inactive_refusal())?;
        let withdrawn = self.panels.withdraw();
        let released_scrapers: Vec<String> = self.scrapers.iter().cloned().collect();
        self.scrapers.clear();
        Ok(UninstallReport {
            state: self.state,
            withdrawn_contributions: withdrawn.contributions,
            dropped_prepared: withdrawn.prepared,
            dropped_observations: 0,
            released_sources: Vec::new(),
            released_scrapers,
            facts_preserved: true,
        })
    }

    /// Drop the index and the source bindings once nothing is in flight.
    pub fn complete_uninstall(&mut self) -> Result<UninstallReport, ApplicationFailure> {
        if self.state != PackageState::Draining {
            return Err(self.inactive_refusal());
        }
        if !self.open_reads.is_empty() {
            return Err(refusal_with(
                "analytics_drain_pending",
                RecoveryAction::RetryAfterRecovery,
            )
            .with_presentation_arg("openReads", &self.open_reads.len().to_string()));
        }
        let dropped_observations = self.index.len();
        self.index = ObservationIndex::new();
        self.recorded.clear();
        let released_sources: Vec<String> = self.sources.keys().cloned().collect();
        self.sources.clear();
        self.state = crate::state_machine::analytics_package::transition(
            self.state,
            crate::state_machine::analytics_package::Event::CompleteUninstall,
        )
        .expect("a drained package can complete uninstall");
        Ok(UninstallReport {
            state: self.state,
            withdrawn_contributions: Vec::new(),
            dropped_prepared: 0,
            dropped_observations,
            released_sources,
            released_scrapers: Vec::new(),
            facts_preserved: true,
        })
    }

    /// Reconcile one scope and metric and apply the outcome to the core facts.
    fn apply_reconciliation(
        &mut self,
        scope_ref: &str,
        metric: &str,
        ingested: &token_usage_detector::binding::BoundObservationKey,
    ) -> Result<GroupOutcome, ApplicationFailure> {
        let metric = canonical_metric_id(metric);
        let group = self.index.observations_for(scope_ref, metric);
        let view =
            SettlementView::derive(scope_ref, metric, &group, &self.correlation, |source| {
                self.authority.eligibility(source).is_settlement()
            })?;
        let mut current = BTreeMap::new();
        let mut recorded = None;
        let mut display_only = false;
        for sample in view.samples {
            let authoritative = sample.authoritative;
            if !sample.eligible {
                display_only |= authoritative.key() == *ingested;
                continue;
            }
            if !sample.recordable {
                continue;
            }
            let identity = settlement_identity(&authoritative, &sample.provenance);
            let id = fact_id(scope_ref, metric, &identity);
            let receipt = self.facts.record(MeteringFact {
                fact_id: id.clone(),
                scope_ref: scope_ref.to_owned(),
                metric: metric.to_owned(),
                value: sample.value.value,
                unit: sample.value.unit,
                quality: sample.value.quality,
                eligibility: crate::facts::SettlementEligibility::SettlementEligible,
                source_ref: authoritative.source_ref().to_owned(),
                observed_at: authoritative.observation.observed_at.clone(),
            });
            current.insert(id, sample.provenance);
            let is_ingested = authoritative.key() == *ingested;
            if recorded.is_none() || is_ingested {
                recorded = Some((receipt, is_ingested));
            }
        }

        let group_key = (scope_ref.to_owned(), metric.to_owned());
        let previous = self.recorded.remove(&group_key).unwrap_or_default();
        let mut withdrawn = None;
        for (id, provenance) in previous {
            if current.contains_key(&id) {
                continue;
            }
            // A dispute preserves the last definite settlement only while its own
            // evidence is live. It cannot protect an unrelated withdrawn charge.
            if provenance.keys.iter().any(|key| {
                self.index.get(key).is_some_and(|live| {
                    live.scope_ref() == scope_ref
                        && series_ids(live).any(|id| id == metric)
                        && live
                            .measurement_ref
                            .as_ref()
                            .zip(provenance.measurement.as_ref())
                            .is_none_or(|(now, old)| now == old)
                        && (view.disputed_keys.contains(key)
                            || provenance
                                .measurement
                                .as_ref()
                                .is_some_and(|m| view.disputed_measurements.contains(m)))
                })
            }) {
                current.insert(id, provenance);
            } else {
                withdrawn = Some(self.facts.retract(&id));
            }
        }
        if !current.is_empty() {
            self.recorded.insert(group_key, current);
        }
        Ok(if view.disputed_keys.contains(ingested) {
            GroupOutcome::Ambiguous
        } else if self.index.get(ingested).is_none()
            && let Some(receipt) = withdrawn.take()
        {
            GroupOutcome::Withdrawn(receipt)
        } else if display_only {
            GroupOutcome::DisplayOnly
        } else if let Some((receipt, authoritative_is_ingested)) = recorded {
            GroupOutcome::Recorded {
                receipt,
                authoritative_is_ingested,
            }
        } else if let Some(receipt) = withdrawn {
            GroupOutcome::Withdrawn(receipt)
        } else {
            GroupOutcome::Empty
        })
    }

    fn require_active(&self) -> Result<(), ApplicationFailure> {
        if self.state == PackageState::Active {
            return Ok(());
        }
        Err(self.inactive_refusal())
    }

    fn require_readable(&self) -> Result<(), ApplicationFailure> {
        if matches!(self.state, PackageState::Active) {
            return Ok(());
        }
        Err(self.inactive_refusal())
    }

    fn inactive_refusal(&self) -> ApplicationFailure {
        refusal_with(
            "analytics_package_inactive",
            RecoveryAction::InstallOrRetryRuntime,
        )
        .with_field("state")
        .with_presentation_arg("state", self.state.id())
    }
}

/// The identity one settled measurement's fact is keyed by.
///
/// A host-issued measurement is stable across the sources that report it; a
/// single source's observation is its own; an unlinked group resolved by
/// priority is one group identity, so a later higher-priority report updates the
/// same fact instead of adding a second one.
fn settlement_identity(authoritative: &BoundObservation, provenance: &Provenance) -> String {
    if let Some(measurement) = &authoritative.measurement_ref {
        return format!("measurement:{measurement}");
    }
    if provenance
        .keys
        .iter()
        .all(|key| key.source_ref == authoritative.source_ref())
    {
        let key = authoritative.key();
        return format!(
            "observation:{}:{}:{}",
            key.source_ref, key.source_epoch, key.observation_id
        );
    }
    "unlinked".to_owned()
}

fn fact_id(scope_ref: &str, metric: &str, identity: &str) -> String {
    format!("{scope_ref}#{identity}#{metric}")
}

#[cfg(test)]
mod tests;
