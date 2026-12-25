use lico_extension_contracts::usage::UsageObservation;
use serde_json::Value;

pub fn read_observation(mut json: Value) -> Result<UsageObservation, &'static str> {
    if json["schema"] != "licoup.usage-observation.v1" {
        return Err("schema");
    }
    for field in ["intervalStart", "cost"] {
        if json.get(field).is_some_and(Value::is_null) {
            return Err(field);
        }
    }
    // The shared C11 validator only accepts the owner's stamp. Check the
    // released discriminator first, or this consumer would accept both wires.
    json["schema"] = token_usage_detector::usage::wire::USAGE.into();
    let mut parsed = UsageObservation::from_value(json).map_err(|_| "observation")?;
    parsed.schema = lico_extension_contracts::wire::USAGE.into();
    Ok(parsed)
}
