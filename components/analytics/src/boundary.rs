use lico_extension_contracts::ApplicationFailure;
use lico_extension_contracts::usage::{UsageObservation, UsageOperation};
use serde::Serialize;
use serde_json::Value;
use token_usage_detector::binding::{BoundObservation, SourceBinding};
use token_usage_detector::collection::QueryPage as DetectorPage;
use token_usage_detector::metrics as general;
use token_usage_detector::normalize::OtlpSumNormalizer;

use crate::{canonical_metric_id, refusal, usage_failure};

const RELEASED_SCHEMA: &str = lico_extension_contracts::wire::USAGE;
const OWNER_SCHEMA: &str = token_usage_detector::usage::wire::USAGE;

// ISO 4217 Maintenance Agency List One, excluding testing and no-currency codes.
pub(crate) const ISO_4217_CURRENCIES: &[&str] = &[
    "AED", "AFN", "ALL", "AMD", "AOA", "ARS", "AUD", "AWG", "AZN", "BAM", "BBD", "BDT", "BHD",
    "BIF", "BMD", "BND", "BOB", "BOV", "BRL", "BSD", "BTN", "BWP", "BYN", "BZD", "CAD", "CDF",
    "CHE", "CHF", "CHW", "CLF", "CLP", "CNY", "COP", "COU", "CRC", "CUP", "CVE", "CZK", "DJF",
    "DKK", "DOP", "DZD", "EGP", "ERN", "ETB", "EUR", "FJD", "FKP", "GBP", "GEL", "GHS", "GIP",
    "GMD", "GNF", "GTQ", "GYD", "HKD", "HNL", "HTG", "HUF", "IDR", "ILS", "INR", "IQD", "IRR",
    "ISK", "JMD", "JOD", "JPY", "KES", "KGS", "KHR", "KMF", "KPW", "KRW", "KWD", "KYD", "KZT",
    "LAK", "LBP", "LKR", "LRD", "LSL", "LYD", "MAD", "MDL", "MGA", "MKD", "MMK", "MNT", "MOP",
    "MRU", "MUR", "MVR", "MWK", "MXN", "MXV", "MYR", "MZN", "NAD", "NGN", "NIO", "NOK", "NPR",
    "NZD", "OMR", "PAB", "PEN", "PGK", "PHP", "PKR", "PLN", "PYG", "QAR", "RON", "RSD", "RUB",
    "RWF", "SAR", "SBD", "SCR", "SDG", "SEK", "SGD", "SHP", "SLE", "SOS", "SRD", "SSP", "STN",
    "SVC", "SYP", "SZL", "THB", "TJS", "TMT", "TND", "TOP", "TRY", "TTD", "TWD", "TZS", "UAH",
    "UGX", "USD", "USN", "UYI", "UYU", "UYW", "UZS", "VED", "VES", "VND", "VUV", "WST", "XAD",
    "XAF", "XAG", "XAU", "XBA", "XBB", "XBC", "XBD", "XCD", "XCG", "XDR", "XOF", "XPD", "XPF",
    "XPT", "XSU", "XUA", "YER", "ZAR", "ZMW", "ZWG",
];

fn assigned_currency(code: &str) -> bool {
    ISO_4217_CURRENCIES.binary_search(&code).is_ok()
}

pub fn canonicalize_bound_observation(
    mut bound: BoundObservation,
) -> Result<BoundObservation, ApplicationFailure> {
    let observation = &mut bound.observation;
    if !matches!(observation.schema.as_str(), RELEASED_SCHEMA | OWNER_SCHEMA) {
        return Err(refusal("usage_observation_invalid").with_field("schema"));
    }
    for (id, mut reading) in std::mem::take(&mut observation.metrics) {
        let canonical = canonical_metric_id(&id);
        if canonical == canonical_metric_id(general::COST) && observation.cost.is_some() {
            return Err(refusal("analytics_double_count_series").with_field("metrics"));
        }
        for included in &mut reading.includes {
            *included = canonical_metric_id(included).to_owned();
        }
        if reading.includes.len() > 1 {
            let mut seen = std::collections::BTreeSet::new();
            if reading.includes.iter().any(|id| !seen.insert(id)) {
                return Err(refusal("usage_metric_invalid").with_field("metrics.includes"));
            }
        }
        if observation
            .metrics
            .insert(canonical.to_owned(), reading)
            .is_some()
        {
            return Err(refusal("analytics_double_count_series").with_field("metrics"));
        }
    }
    validate_released(observation)?;
    observation.schema = RELEASED_SCHEMA.to_owned();
    Ok(bound)
}

fn validate_released(observation: &UsageObservation) -> Result<(), ApplicationFailure> {
    for (field, value) in [
        ("observationId", &observation.observation_id),
        ("sourceEpoch", &observation.source_epoch),
        ("scopeRef", &observation.scope_ref),
    ] {
        if !(1..=160).contains(&value.chars().count()) {
            return Err(refusal("usage_observation_invalid").with_field(field));
        }
    }
    if observation.revision == 0 {
        return Err(refusal("usage_observation_invalid").with_field("revision"));
    }
    for (field, value) in [
        ("observedAt", Some(observation.observed_at.as_str())),
        ("intervalStart", observation.interval_start.as_deref()),
    ] {
        if let Some(value) = value {
            instant(value, field)?;
        }
    }
    if observation.metrics.is_empty() != (observation.operation == UsageOperation::Retract) {
        return Err(refusal("usage_observation_invalid").with_field("metrics"));
    }
    for (metric, reading) in &observation.metrics {
        if !lico_extension_contracts::is_namespaced(metric) {
            return Err(refusal("usage_observation_invalid").with_field("metrics"));
        }
        if !(1..=64).contains(&reading.unit.chars().count()) {
            return Err(refusal("usage_metric_invalid").with_field("metrics.unit"));
        }
        if reading.value.as_ref().is_some_and(|v| v.len() > 38) {
            return Err(refusal("usage_metric_invalid").with_field("metrics.value"));
        }
        if let Some(standard) = general::standard_metric(crate::metrics::owner_metric_id(metric))
            && reading.unit != standard.unit
            && !(standard.metric == general::COST && assigned_currency(&reading.unit))
        {
            return Err(refusal("usage_unit_mismatch").with_field("unit"));
        }
        reading.validate(metric).map_err(usage_failure)?;
    }
    if let Some(cost) = &observation.cost {
        if cost.amount.as_ref().is_some_and(|v| v.len() > 38) {
            return Err(refusal("usage_cost_invalid").with_field("cost.amount"));
        }
        if !assigned_currency(&cost.currency) {
            return Err(refusal("usage_cost_invalid").with_field("cost.currency"));
        }
        cost.validate().map_err(usage_failure)?;
    }
    Ok(())
}

pub(crate) fn instant(raw: &str, field: &str) -> Result<time::OffsetDateTime, ApplicationFailure> {
    let invalid = || refusal("usage_observation_invalid").with_field(field);
    if !matches!(raw.as_bytes().get(10), Some(b'T' | b't')) {
        return Err(invalid());
    }
    time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc3339)
        .map_err(|_| invalid())
}

fn canonical_rfc3339_utc(raw: &str, field: &str) -> Result<String, ApplicationFailure> {
    let utc = instant(raw, field)?
        .checked_to_offset(time::UtcOffset::UTC)
        .filter(|t| (0..=9999).contains(&t.year()))
        .ok_or_else(|| refusal("usage_observation_invalid").with_field(field))?;
    let mut text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        utc.year(),
        u8::from(utc.month()),
        utc.day(),
        utc.hour(),
        utc.minute(),
        utc.second()
    );
    if utc.nanosecond() != 0 {
        text.push_str(format!(".{:09}", utc.nanosecond()).trim_end_matches('0'));
    }
    text.push('Z');
    Ok(text)
}

pub fn normalize_otlp_sum(
    normalizer: &OtlpSumNormalizer,
    payload: &Value,
    binding: &SourceBinding,
) -> Result<Vec<BoundObservation>, ApplicationFailure> {
    // The detector wraps every OTLP instrument name in the source namespace.
    // Recognize qualified general names (including `tokens.input`), not a bare
    // vendor instrument like `items` that happens to share a standard suffix.
    let general = payload["name"].as_str().and_then(|name| {
        general::standard().iter().find(|standard| {
            name == standard.metric
                || name == canonical_metric_id(standard.metric)
                || (name.contains('.') && standard.metric.strip_prefix("metera.") == Some(name))
        })
    });
    let mut projected = payload.clone();
    if let Some(standard) = general {
        if payload.get("unit").and_then(Value::as_str) != Some(standard.unit) {
            return Err(refusal("usage_unit_mismatch").with_field("unit"));
        }
        // The owner derives the observation identity from the instrument name.
        projected["name"] = canonical_metric_id(standard.metric).into();
    }
    if let Some(points) = projected.get_mut("points").and_then(Value::as_array_mut) {
        for point in points {
            for field in ["time", "start"] {
                if let Some(raw) = point.get(field).and_then(Value::as_str) {
                    point[field] = canonical_rfc3339_utc(raw, field)?.into();
                }
            }
        }
    }
    let observations = normalizer
        .normalize(&projected, binding)
        .map_err(usage_failure)?;
    observations
        .into_iter()
        .map(|mut bound| {
            if let Some(standard) = general {
                let metrics = &mut bound.observation.metrics;
                let (_, reading) = metrics.pop_first().expect("one metric per OTLP point");
                metrics.insert(standard.metric.to_owned(), reading);
            }
            canonicalize_bound_observation(bound)
        })
        .collect()
}

/// Serialize an extension observation, omitting absent optional properties as
/// required by the released schema (the owner serializes them as JSON null).
pub fn usage_observation_json(observation: &UsageObservation) -> Result<Value, serde_json::Error> {
    let mut value = serde_json::to_value(observation)?;
    let fields = value
        .as_object_mut()
        .expect("a usage observation is an object");
    if observation.interval_start.is_none() {
        fields.remove("intervalStart");
    }
    if observation.cost.is_none() {
        fields.remove("cost");
    }
    Ok(value)
}

/// A detector-validated page with the released extension JSON representation.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct QueryPage(#[serde(with = "PageWire")] pub(crate) DetectorPage);

impl std::ops::Deref for QueryPage {
    type Target = DetectorPage;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Serialize)]
#[serde(remote = "DetectorPage", rename_all = "camelCase")]
struct PageWire {
    source_epoch: String,
    scope_ref: String,
    #[serde(serialize_with = "serialize_observations")]
    observations: Vec<UsageObservation>,
    next_cursor: Option<String>,
    has_more: bool,
}

fn serialize_observations<S: serde::Serializer>(
    observations: &[UsageObservation],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeSeq;
    let mut sequence = serializer.serialize_seq(Some(observations.len()))?;
    for observation in observations {
        sequence.serialize_element(
            &usage_observation_json(observation).map_err(serde::ser::Error::custom)?,
        )?;
    }
    sequence.end()
}
