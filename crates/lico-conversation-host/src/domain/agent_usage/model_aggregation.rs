//! Historical accounting only. None of these identities advertise runnable models.

use crate::domain::model_registry::{RegistrySnapshot, refresh_cached_snapshot_for_state_root};
use agent_statistics::contract::{ModelTokenUsageSummary as Usage, UNATTRIBUTED_MODEL};
use agent_statistics::variant::{UsageVariant, is_placeholder_id, model_selection};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;

#[cfg(test)]
mod tests;

pub(super) fn project(params: &Value, result: &mut Value) {
    let root = params
        .get("stateRoot")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(Path::new);
    let registry = refresh_cached_snapshot_for_state_root(root);
    if let Some(reports) = result.get_mut("reports").and_then(Value::as_array_mut) {
        for report in reports {
            project_report(&registry, report);
        }
        if !registry.revision().is_empty() {
            result["modelRegistryRevision"] = json!(registry.revision());
        }
    } else {
        project_report(&registry, result);
    }
}

fn project_report(registry: &RegistrySnapshot, report: &mut Value) {
    if !registry.revision().is_empty() {
        report["modelRegistryRevision"] = json!(registry.revision());
    }
    let Some(agents) = report.get_mut("agents").and_then(Value::as_array_mut) else {
        return;
    };
    for agent in agents {
        let id = agent["agentId"].as_str().unwrap_or_default().to_owned();
        let Some(history) = agent.get_mut("history") else {
            continue;
        };
        let mut rollup = history.get("modelTokenUsage").map(|_| Models::new());
        if let Some(days) = history.get_mut("dailyUsage").and_then(Value::as_array_mut) {
            for day in days {
                let models = read_bucket(registry, &id, day);
                if let Some(total) = &mut rollup {
                    for (key, model) in &models {
                        let entry = total.entry(key.clone()).or_default();
                        entry.name.clone_from(&model.name);
                        entry.canonical |= model.canonical;
                        entry.unspecified.merge(model.unspecified);
                        for (variant, usage) in &model.variants {
                            entry
                                .variants
                                .entry(variant.clone())
                                .or_default()
                                .merge(*usage);
                        }
                    }
                }
                publish(day, models);
            }
        }
        if let Some(total) = rollup {
            let models = if total.is_empty() {
                read_bucket(registry, &id, history)
            } else {
                total
            };
            publish(history, models);
        }
    }
}

type Models = BTreeMap<String, Model>;

#[derive(Default)]
struct Model {
    name: String,
    canonical: bool,
    variants: BTreeMap<String, Usage>,
    unspecified: Usage,
}

fn publish(bucket: &mut Value, models: Models) {
    if models.is_empty() {
        return;
    }
    let mut totals = Map::new();
    let mut details = Map::new();
    for (id, model) in models {
        // Derive all six totals from disjoint buckets. Cached input is
        // included in prompt tokens and is never added to total tokens.
        let mut total = model.unspecified;
        let mut variants = Map::new();
        for (variant, usage) in model.variants {
            total.merge(usage);
            variants.insert(variant, usage.to_json());
        }
        let mut value = total.to_json();
        value["displayName"] = Value::String(model.name);
        value["isCanonical"] = Value::Bool(model.canonical);
        value["variants"] = Value::Object(variants);
        value["unattributedVariantUsage"] = model.unspecified.to_json();
        totals.insert(id.clone(), Value::from(total.total_tokens));
        details.insert(id, value);
    }
    bucket["modelUsage"] = Value::Object(totals);
    bucket["modelTokenUsage"] = Value::Object(details);
}

fn read_bucket(registry: &RegistrySnapshot, agent: &str, bucket: &Value) -> Models {
    let mut models = Models::new();
    if let Some(rows) = bucket["rawModelUsage"]
        .as_array()
        .filter(|rows| !rows.is_empty())
    {
        for row in rows {
            let encoded;
            let raw = match &row["model"] {
                Value::String(id) => id.as_str(),
                selector @ Value::Object(_) => {
                    encoded = selector.to_string();
                    &encoded
                }
                _ => "",
            };
            let (identity, variant) =
                resolve(registry, agent, raw, UsageVariant::from_metadata(row));
            let model = models.entry(identity.id).or_default();
            model.name = identity.name;
            model.canonical |= identity.canonical;
            let usage = Usage::from_json(row);
            if variant.is_empty() {
                model.unspecified.merge(usage);
            } else {
                model.variants.entry(variant).or_default().merge(usage);
            }
        }
    } else if let Some(legacy) = bucket["modelTokenUsage"].as_object() {
        // A published legacy bucket may be the only surviving attribution.
        // Keep its keys and derive only the counters missing a variant.
        for (key, value) in legacy {
            let mut model = Model {
                name: value["displayName"].as_str().unwrap_or(key).to_owned(),
                canonical: value["isCanonical"].as_bool().unwrap_or(false),
                ..Default::default()
            };
            let mut represented = Usage::default();
            if let Some(variants) = value["variants"].as_object() {
                for (label, counts) in variants {
                    let usage = Usage::from_json(counts);
                    represented.merge(usage);
                    model.variants.insert(label.clone(), usage);
                }
            }
            model.unspecified = Usage::from_json(value).saturating_sub(represented);
            models.insert(key.clone(), model);
        }
    }
    models
}

#[derive(Debug)]
struct Identity {
    id: String,
    name: String,
    canonical: bool,
}

impl Identity {
    fn known(id: &str, name: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            canonical: true,
        }
    }
}

#[derive(Default)]
struct Parts<'a> {
    effort: Option<&'a str>,
    speed: Option<&'static str>,
    window: Option<&'static str>,
    fusion: Option<String>,
}

impl Parts<'_> {
    fn key(&self, observed: &UsageVariant) -> String {
        let effort = observed.effort.as_deref().or(self.effort);
        let speed = self
            .speed
            .or((observed.fast == Some(true)).then_some("fast"));
        [effort, speed, self.window, self.fusion.as_deref()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("+")
    }
}

fn resolve(
    registry: &RegistrySnapshot,
    agent: &str,
    raw: &str,
    observed: UsageVariant,
) -> (Identity, String) {
    let selection = model_selection(raw);
    let observed = observed.with_fallback(&selection.variant);
    let mut id = selection.id.as_str();
    let mut provider = selection.provider_id.as_deref();
    if agent == "factory"
        && let Some((route, inner)) = id.strip_prefix("custom:").and_then(|s| s.split_once('/'))
    {
        provider = Some(if route.eq_ignore_ascii_case("chatgpt") {
            "openai"
        } else {
            route
        });
        id = inner;
    }
    let normalized = id.to_ascii_lowercase();
    let mut parts = Parts::default();
    let identity = if is_placeholder_id(id)
        || normalized.rsplit('/').next() == Some("current-model")
        || registry.is_provider_label(id)
        || normalized == agent
        || matches!(
            normalized.as_str(),
            "openai" | "chatgpt" | "anthropic" | "google" | "cognition" | "moonshotai" | "deepseek"
        ) {
        Identity {
            id: UNATTRIBUTED_MODEL.into(),
            name: UNATTRIBUTED_MODEL.into(),
            canonical: false,
        }
    } else if let Some((model, extracted)) = known_selector(registry, agent, &normalized, provider)
    {
        parts = extracted;
        model
    } else {
        let key = if agent == "devin" && !id.starts_with("devin/") {
            format!("devin/{id}")
        } else if let Some(provider) = provider {
            format!("{provider}/{id}")
        } else {
            id.to_owned()
        };
        Identity {
            id: key,
            name: id.to_owned(),
            canonical: false,
        }
    };
    (identity, parts.key(&observed))
}

fn known_selector<'a>(
    registry: &RegistrySnapshot,
    agent: &str,
    id: &'a str,
    provider: Option<&str>,
) -> Option<(Identity, Parts<'a>)> {
    if matches!(
        id,
        "codex-auto-review" | "space-bunny-free" | "gemma4:e4b" | "<synthetic>"
    ) {
        return None;
    }
    let mut parts = Parts::default();
    let mut stem = id;
    if agent == "devin" {
        stem = stem.strip_prefix("devin/").unwrap_or(stem);
        if matches!(stem, "compactor" | "summarizer") {
            return None;
        }
        if let Some(fusion) = stem.strip_prefix("fusion-") {
            let (lead, sidekick) = fusion.split_once("-sidekick-")?;
            if lead.is_empty() || sidekick.is_empty() {
                return None;
            }
            stem = lead;
            let mut sub = Parts::default();
            let base = split_variant(agent, sidekick, &mut sub);
            let label = lookup(registry, agent, base, provider)
                .map(|model| {
                    let short = model
                        .id
                        .split_once('/')
                        .map_or(model.id.as_str(), |(_, s)| s);
                    format!("{short}{}", &sidekick[base.len()..])
                })
                .unwrap_or_else(|| sidekick.to_owned());
            parts.fusion = Some(format!("fusion:{label}"));
        }
    }
    let base = split_variant(agent, stem, &mut parts);
    let model = if let Some(model) = lookup(registry, agent, base, provider) {
        model
    } else if base != stem {
        parts = Parts {
            fusion: parts.fusion,
            ..Default::default()
        };
        lookup(registry, agent, stem, provider)?
    } else {
        return None;
    };
    // A stable alias can point at a catalog entry whose own ID is a speed
    // or context tier. Only a real canonical sibling proves its parent.
    if let Some((base, tier @ ("fast" | "1m" | "256k"))) = model.id.rsplit_once('-')
        && let Some(parent) = registry.canonical_model(base)
    {
        match tier {
            "fast" => parts.speed = Some("fast"),
            "1m" => parts.window = Some("1m"),
            _ => parts.window = Some("256k"),
        }
        return Some((Identity::known(&parent.id, &parent.display_name), parts));
    }
    Some((model, parts))
}

fn standard_agent(agent: &str) -> bool {
    matches!(
        agent,
        "codex"
            | "claude-code"
            | "copilot"
            | "opencode"
            | "pi"
            | "kilo-code"
            | "cursor"
            | "command-code"
            | "deepseek-harness"
            | "factory"
    )
}

fn split_variant<'a>(agent: &str, mut id: &'a str, parts: &mut Parts<'a>) -> &'a str {
    let standard = standard_agent(agent);
    loop {
        if standard
            && parts.window.is_none()
            && let Some(base) = id.strip_suffix("[1m]")
        {
            parts.window = Some("1m");
            id = base;
            continue;
        }
        let Some((base, suffix)) = id.rsplit_once('-') else {
            break;
        };
        match suffix {
            "fast" if parts.speed.is_none() && (standard || agent == "devin") => {
                parts.speed = Some("fast")
            }
            "lightning" if parts.speed.is_none() && agent == "devin" => {
                parts.speed = Some("lightning")
            }
            "highspeed" if agent == "kimi-code" && base == "kimi-k3.1-pro" => {
                parts.speed = Some("highspeed")
            }
            "1m" | "256k" if parts.window.is_none() && (standard || agent == "kimi-code") => {
                parts.window = Some(if suffix == "1m" { "1m" } else { "256k" })
            }
            "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                if parts.effort.is_none() && matches!(agent, "devin" | "antigravity") =>
            {
                parts.effort = Some(suffix)
            }
            _ => break,
        }
        id = base;
    }
    id
}

fn lookup(
    registry: &RegistrySnapshot,
    agent: &str,
    id: &str,
    provider: Option<&str>,
) -> Option<Identity> {
    if let Some(model) = provider
        .and_then(|p| registry.canonical_model(&format!("{p}/{id}")))
        .or_else(|| registry.resolve_historical_stem(id, agent))
    {
        return Some(Identity::known(&model.id, &model.display_name));
    }
    let (lab, short) = id
        .split_once('/')
        .map_or((None, id), |(lab, short)| (Some(lab), short));
    let common = standard_agent(agent) || agent == "devin";
    let (canonical, name) = match short {
        "swe-2" if agent == "devin" => ("cognition/swe-2", "SWE-2"),
        "swe-2.1" | "swe-2-1" if agent == "devin" => ("cognition/swe-2.1", "SWE-2.1"),
        "swe-2-flash" if agent == "devin" => ("cognition/swe-2-flash", "SWE-2 Flash"),
        "swe-1.6" | "swe-1-6" if agent == "devin" => ("cognition/swe-1.6", "SWE-1.6"),
        "swe-1.5" | "swe-1-5" if agent == "devin" => ("cognition/swe-1.5", "SWE-1.5"),
        "k3" | "kimi:k3" | "kimi-code-k3"
            if agent == "kimi-code" && matches!(lab, None | Some("kimi-code")) =>
        {
            return Some(Identity::known("moonshotai/kimi-k3", "Kimi K3"));
        }
        "kimi-k3" if common || agent == "kimi-code" => ("moonshotai/kimi-k3", "Kimi K3"),
        "kimi-k3.1-pro" if common || agent == "kimi-code" => {
            ("moonshotai/kimi-k3.1-pro", "Kimi K3.1 Pro")
        }
        "gpt-6.3-astra" if common => ("openai/gpt-6.3-astra", "GPT-6.3 Astra"),
        "gpt-6-3-astra" if agent == "devin" => ("openai/gpt-6.3-astra", "GPT-6.3 Astra"),
        "gpt-6.2-astra" if common => ("openai/gpt-6.2-astra", "GPT-6.2 Astra"),
        "gpt-6-2-astra" if agent == "devin" => ("openai/gpt-6.2-astra", "GPT-6.2 Astra"),
        "gpt-6.2-sol" if common => ("openai/gpt-6.2-sol", "GPT-6.2 Sol"),
        "gpt-6-2-sol" if agent == "devin" => ("openai/gpt-6.2-sol", "GPT-6.2 Sol"),
        "gpt-6-astra" if common => ("openai/gpt-6-astra", "GPT-6 Astra"),
        "gpt-6-luna" if common => ("openai/gpt-6-luna", "GPT-6 Luna"),
        "claude-opus-5-5" | "claude-opus-5.5" if common || agent == "antigravity" => {
            ("anthropic/claude-opus-5-5", "Claude Opus 5.5")
        }
        "claude-sonnet-5-5" | "claude-sonnet-5.5" if common || agent == "antigravity" => {
            ("anthropic/claude-sonnet-5-5", "Claude Sonnet 5.5")
        }
        "claude-fable-5-2" | "claude-fable-5.2" if common => {
            ("anthropic/claude-fable-5-2", "Claude Fable 5.2")
        }
        "gemini-4-neon" if common || agent == "antigravity" => {
            ("google/gemini-4-neon", "Gemini 4 Neon")
        }
        "gemini-4-carbon" if common || agent == "antigravity" => {
            ("google/gemini-4-carbon", "Gemini 4 Carbon")
        }
        "gemini-4-hydrogen" if common || agent == "antigravity" => {
            ("google/gemini-4-hydrogen", "Gemini 4 Hydrogen")
        }
        "gemini-4-argon" if common || agent == "antigravity" => {
            ("google/gemini-4-argon", "Gemini 4 Argon")
        }
        "gemini-4-hydrogen-tiered" if common || agent == "antigravity" => (
            "google/gemini-4-hydrogen-tiered",
            "Gemini 4 Hydrogen Tiered",
        ),
        "gemini-3.5-flash-lite" if common || agent == "antigravity" => {
            ("google/gemini-3.5-flash-lite", "Gemini 3.5 Flash Lite")
        }
        _ => return None,
    };
    if lab.is_some_and(|lab| !canonical.starts_with(&format!("{lab}/"))) {
        return None;
    }
    Some(Identity::known(canonical, name))
}
