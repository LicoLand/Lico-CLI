use super::*;

pub(super) fn print_json(value: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_else(|_| "{}".to_string())
    );
}

pub(super) fn print_usage() {
    eprintln!(
        "Usage:\n  lico [--data-home <dir>] [--owner-pid <pid>] <command>\n  lico conversation serve --stdio\n  lico [--cli-path <file>] [--approved-digest <hex>] mcp start\n\nCommands (generated from native admission):"
    );
    for line in lico::ffi::commands::cli_command_help() {
        eprintln!("{line}");
    }
    eprintln!(
        "\nUse `lico commands` for exact option kinds, requirements, constraints, and RPC methods.\nUse --stdin-json true to read one private JSON object from stdin instead of argv.\nCanonical conversation and strategy execution use the durable native host."
    );
}
