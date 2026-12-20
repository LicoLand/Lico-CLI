# LicoUp-CLI development

- Iterate with standard Cargo commands (`cargo check`, `cargo test -p <crate>`).
- Initialize local SQLite databases and JSON state documents idempotently within each owning store (`CREATE TABLE IF NOT EXISTS` and safe defaults), preserving existing records and unrecognized fields. Isolate unrelated feature stores so optional store failures never block startup.
- Normal local runs and installed clients use `~/.lico-up` unless `LICOUP_HOME` selects a different data directory. Automated unit and process tests must use a fresh temporary `LICOUP_HOME` (`0700` on Unix) and never read or modify `~/.lico-up`.
- Expose native capabilities symmetrically through `licoup <subcommand> --json` and JSON-RPC 2.0 over `licoup serve --stdio`. See [the Desktop process contract](docs/CLI-JSONRPC-CONTRACT.md) for framing, method parameters, stream notifications, cancellation, and `--exclusive-data-home` operations.
- Write behavioral unit and process tests over synthetic fixtures. Do not add source-text regex tests or custom Node regression wrappers.

Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace` before delivery.
