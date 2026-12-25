fn main() {
    compile_store_format();
    let source = "resources/state-machines.json";
    println!("cargo:rerun-if-changed={source}");
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"))
        .join("state_machines.rs");
    lico_state_machine_codegen::compile_file(source, output)
        .expect("compile conversation state machines");
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Format {
    current: u32,
    continuity: u32,
    current_directory: String,
    current_alias: String,
    published_imports: Vec<Import>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Import {
    schema: u32,
    directory: String,
}

fn compile_store_format() {
    const SOURCE: &str = "resources/store-format.json";
    println!("cargo:rerun-if-changed={SOURCE}");
    let Format {
        current,
        continuity,
        current_directory,
        current_alias,
        published_imports,
    } = serde_json::from_slice(&std::fs::read(SOURCE).expect("read store format"))
        .expect("parse store format");
    assert!(current > 0 && continuity > 0);
    assert!(
        !current_directory.is_empty()
            && current_directory != "quarantined"
            && current_directory
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'-')
    );
    let valid_alias =
        |name: &str, version: u32| name.strip_prefix('v') == Some(version.to_string().as_str());
    assert!(valid_alias(&current_alias, current));
    let mut imports = std::collections::BTreeMap::new();
    for Import { schema, directory } in published_imports {
        assert!(schema > 0 && schema < current && valid_alias(&directory, schema));
        assert!(imports.insert(schema.to_string(), directory).is_none());
    }
    let imports = imports.into_iter().collect::<Vec<_>>();
    let output = std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR"));
    std::fs::write(
        output.join("store_format.rs"),
        format!(
            r#"
pub const CURRENT_SCHEMA_VERSION: &str = "{current}";
pub const CURRENT_DIRECTORY: &str = {current_directory:?};
pub const CURRENT_ALIAS: &str = {current_alias:?};
pub const PUBLISHED_IMPORTS: &[(&str, &str)] = &{imports:?};
pub const CONTINUITY_VERSION: u32 = {continuity};
"#
        ),
    )
    .expect("write validated store format");
}
