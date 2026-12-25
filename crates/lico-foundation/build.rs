use std::env;
use std::fs;
use std::path::PathBuf;

mod resource_schema;

fn main() {
    println!("cargo:rerun-if-changed=resources/gateway-runtime.json");
    println!("cargo:rerun-if-changed=resources/upstream-endpoints.json");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
    let raw = fs::read_to_string("resources/gateway-runtime.json")
        .expect("read resources/gateway-runtime.json");
    let port = resource_schema::gateway_port(&raw).expect("invalid gateway-runtime.json");
    let generated = format!(
        "/// Default TCP port bound by the local Gateway Runtime when no override is supplied.\npub const DEFAULT_PORT: u16 = {port};\n/// Loopback HTTP origin derived from [`DEFAULT_PORT`].\npub const DEFAULT_LOOPBACK_ORIGIN: &str = \"http://127.0.0.1:{port}\";\n"
    );
    fs::write(out.join("gateway_runtime_defaults.rs"), generated)
        .expect("write gateway_runtime_defaults.rs");

    let raw = fs::read_to_string("resources/upstream-endpoints.json")
        .expect("read resources/upstream-endpoints.json");
    let endpoints =
        resource_schema::upstream_constants(&raw).expect("invalid upstream-endpoints.json");
    fs::write(out.join("upstream_endpoints.rs"), endpoints).expect("write upstream_endpoints.rs");
}
