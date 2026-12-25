use serde::de::{DeserializeOwned, Error, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use std::{fmt, marker::PhantomData, num::NonZeroU16};
use url::Url;

// Derived struct deserializers also accept positional arrays. These documents
// require named fields, including at the nested gateway_runtime boundary.
fn object<'de, D: Deserializer<'de>, T: Deserialize<'de>>(input: D) -> Result<T, D::Error> {
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    input.deserialize_map(Object(PhantomData))
}

fn document<T: DeserializeOwned>(raw: &str) -> serde_json::Result<T> {
    let mut input = serde_json::Deserializer::from_str(raw);
    let parsed = object(&mut input)?;
    input.end()?;
    Ok(parsed)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayDefaults {
    schema: String,
    #[serde(deserialize_with = "object")]
    gateway_runtime: GatewayRuntime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayRuntime {
    default_port: NonZeroU16,
}

pub fn gateway_port(raw: &str) -> serde_json::Result<u16> {
    let defaults: GatewayDefaults = document(raw)?;
    if defaults.schema != "licoup.gateway-runtime.v1" {
        return Err(serde_json::Error::custom(
            "unexpected gateway runtime schema",
        ));
    }
    Ok(defaults.gateway_runtime.default_port.get())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Upstreams {
    schema: String,
    kimi_code_usages: String,
    codex_usage: String,
    model_catalog_archive: String,
    github_origin: String,
    github_api_origin: String,
    github_content_origin: String,
}

fn https_url(value: &str) -> serde_json::Result<Url> {
    let url = Url::parse(value).map_err(serde_json::Error::custom)?;
    if url.scheme() != "https"
        || url.domain().is_none_or(|host| host.ends_with('.'))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (value != url.as_str() && value != url.origin().ascii_serialization())
    {
        return Err(serde_json::Error::custom("expected a canonical HTTPS URL"));
    }
    Ok(url)
}

pub fn upstream_constants(raw: &str) -> serde_json::Result<String> {
    let endpoints: Upstreams = document(raw)?;
    if endpoints.schema != "licoup.upstream-endpoints.v1" {
        return Err(serde_json::Error::custom(
            "unexpected upstream endpoints schema",
        ));
    }
    let mut generated = String::new();
    for (name, value) in [
        ("KIMI_CODE_USAGES", endpoints.kimi_code_usages),
        ("CODEX_USAGE", endpoints.codex_usage),
        ("MODEL_CATALOG_ARCHIVE", endpoints.model_catalog_archive),
    ] {
        https_url(&value)?;
        generated.push_str(&format!("pub const {name}: &str = {value:?};\n"));
    }
    for (name, value) in [
        ("GITHUB", endpoints.github_origin),
        ("GITHUB_API", endpoints.github_api_origin),
        ("GITHUB_CONTENT", endpoints.github_content_origin),
    ] {
        let url = https_url(&value)?;
        if value != url.origin().ascii_serialization() {
            return Err(serde_json::Error::custom("expected a bare HTTPS origin"));
        }
        let host = url.domain().expect("validated HTTPS domain");
        generated.push_str(&format!(
            "pub const {name}_ORIGIN: &str = {value:?};\npub const {name}_HOST: &str = {host:?};\n"
        ));
    }
    Ok(generated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn gateway_port_requires_a_closed_versioned_object() {
        let valid =
            r#"{"schema":"licoup.gateway-runtime.v1","gateway_runtime":{"default_port":1}}"#;
        assert_eq!(gateway_port(valid).unwrap(), 1);
        assert_eq!(
            gateway_port(&valid.replace(":1}", ":65535}")).unwrap(),
            65535
        );
        for invalid in [
            valid.replace("v1", "v2"),
            valid.replace("\"schema\"", "\"version\""),
            valid.replace("\"gateway_runtime\"", "\"other\":true,\"gateway_runtime\""),
            valid.replace("\"default_port\"", "\"other\":true,\"default_port\""),
            valid.replace("\"default_port\"", "\"default_port\":2,\"default_port\""),
            valid.replace("{\"default_port\":1}", "[1]"),
            r#"["licoup.gateway-runtime.v1",{"default_port":1}]"#.into(),
            format!("{valid} trailing"),
        ] {
            assert!(gateway_port(&invalid).is_err(), "{invalid}");
        }
        for port in [
            "0", "-1", "65536", "1.0", "1e2", "\"1\"", "null", "true", "1x",
        ] {
            assert!(
                gateway_port(&valid.replace(":1}", &format!(":{port}}}"))).is_err(),
                "{port}"
            );
        }
    }

    #[test]
    fn upstreams_require_closed_schema_and_canonical_https_destinations() {
        let raw = include_str!("resources/upstream-endpoints.json");
        upstream_constants(raw).unwrap();
        let valid: Value = serde_json::from_str(raw).unwrap();
        for (key, value) in [
            ("schema", "licoup.upstream-endpoints.v2"),
            ("unexpected", "https://example.invalid"),
            ("github_origin", "https://example.invalid/path"),
            ("github_api_origin", "https://example.invalid/"),
            ("github_content_origin", "https:///example.invalid"),
            ("kimi_code_usages", "http://example.invalid"),
            ("codex_usage", "https://user@example.invalid"),
            (
                "model_catalog_archive",
                "https://example.invalid/asset#fragment",
            ),
        ] {
            let mut invalid = valid.clone();
            invalid[key] = json!(value);
            assert!(upstream_constants(&invalid.to_string()).is_err(), "{key}");
        }
        assert!(upstream_constants(&format!("{raw}{{}}")).is_err());
    }
}
