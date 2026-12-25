# Lico Crate Layering & Contract Governance

This document describes the implemented workspace layering for `Lico-CLI` (`lico` and `lico-*` crates) and the standalone optional components under `components/`.

## 4-Layer Acyclic DAG

The workspace contains **33 crates** (plus **6 standalone external component crates** under `components/`). Dependencies point strictly downward; no lower layer depends on a higher layer, and no publishable crate depends on a `publish = false` crate.

| Layer | Crates | Responsibility |
|:---|:---|:---|
| **L0 — Contracts & Foundations** | `lico-contracts`, `lico-extension-contracts`, `lico-foundation`, `lico-state-machine-codegen` | Pure contract DTOs, schemas, error codes, CLI/RPC route descriptors, extension/marketplace manifests, portable data-home paths & one-time `~/.lico-up` → `~/.lico` migration, bounded private file I/O, and process supervision. `lico-contracts` depends only on `serde`, `serde_json`, and `thiserror`. |
| **L1 — Primitives, Custody & State** | `lico-sandbox`, `lico-custody`, `lico-client-state`, `lico-application`, `lico-project`, `lico-model-catalog`, `lico-agent-runtime`, `lico-agent-targets`, `lico-agent-adapter-sdk`, `lico-agent-lico-core`, `lico-a4aa-bridge`, `lico-catalog-convergence`, `lico-conversation`, `lico-migrator`, `lico-workflow`, `lico-workflow-store`, `lico-workflow-runtime`, `lico-private-gateway`, `lico-public-gateway` | Seatbelt/platform sandboxing, OS secret-store & LLM API key custody, governed client-state collections (including `appearance-preferences` and `appearance-variables`), protocol-neutral domain cores, workflow/storage engines, and gateway contract libraries. |
| **L2 — Domain Services & Hosts** | `lico-mcp`, `lico-runtime-adapters`, `lico-extensions-host`, `lico-llm-gateway`, `lico-network`, `lico-conversation-host`, `lico-agent-drivers`, `lico-agent-lico-agent` | Vendor runtime drivers, Subagent MCP server/registration, isolated `.licopkg` host + Unified Plugin Marketplace, managed LLM gateway daemon/autostart, Cordinary device networking + Telegram channel lifecycle, and persistent conversation/Prism/stdio-RPC host. |
| **L3 — Assembly & Entries** | `lico` (`lib` + `bin/lico`), `lico-public-gateway-entry` (`bin/lico-telegram-channel`, `publish = false`) | Thin CLI launcher, composition root wiring concrete port implementations once per process (`install_environment_ports()`), FFI surface, and decoupled channel process binary. `lico-public-gateway-entry` depends only on `lico-foundation` and `lico-public-gateway` (never on `lico`). |

## L0 Low-Risk Governance Invariant

- **`lico-contracts`** owns the canonical 8-domain CLI/RPC route tables (`targets`, `statistics`, `gateway`, `network`, `extensions`, `conversation`, `migrate`, `system`), JSON-RPC 2.0 wire envelopes, `ClientErrorCode` / error metadata, governed `client-state` collection allowlists (including `appearance-preferences` and `appearance-variables`), and cross-layer port trait contracts.
- **`lico-extension-contracts`** owns `.licopkg` manifest validation, C14 `host.custody.*` / `host.peer.*` host-bridge contracts, and `lico.marketplace-catalog.v1` registry schemas.
- Changes confined to L1/L2 implementations that leave `lico-contracts` and `lico-extension-contracts` unchanged do not alter external CLI, JSON-RPC, client-state, or plugin contract surfaces.

## External Component & Marketplace Isolation

- All 6 optional component crates under `components/` (`lico-plugin-analytics`, `lico-plugin-endpoint-collaboration`, `-control`, `-transfer`, `-replacement`, `-cleanup`) live in their own workspaces and lockfiles, with zero reverse dependencies from core crates.
- `lico-extensions-host` distributes and hot-updates `.licopkg` packages through `extensions market {source add,source list,refresh,list,search,info,install,update}`, `extensions rollback`, and `extensions uninstall`:
  - Strict Option-2 `Restricted` sandbox mode only (`sandboxMode: "trusted-local"` is rejected).
  - Per-plugin isolated generation directories (`<data-home>/extensions/packages/<id>/<ver>-<digest8>/`) and private state (`<data-home>/extensions/data/<id>/`, `HOME == write_root`).
  - Atomic active-pointer swap preserving the previous generation for rollback.
  - C14 capability-delta gate marking escalating updates `consent_required` (default-deny) until explicitly approved via `--approve-capabilities`.

## Data Home & Identity

- Canonical bundle / Keychain prefix: `land.lico.desktop` (`land.lico.desktop.custody` for the macOS custody helper).
- Canonical default data home: `~/.lico` with boot locator at `~/Library/Application Support/Lico/data-home` (macOS), `%APPDATA%\Lico\data-home` (Windows), or `$XDG_CONFIG_HOME/lico/data-home` (Linux).
- Primary environment variables: `LICO_HOME`, `LICO_PORTABLE_DIR`, `LICO_CLI_BIN`, `LICO_DEBUG`, `LICO_DEVICE_KEY_USER_PRESENCE`, `LICO_MCP_*`.
- On default startup (when no explicit override is set), `lico-foundation::platform::data_home_migration` atomically migrates legacy `~/.lico-up` and `LicoUp/data-home` once (skipping destructive moves when an active OS file lock or live legacy PID lock is detected).
