# Lico CLI

[![License: AGPL-3.0-or-later](https://img.shields.io/badge/license-AGPL--3.0--or--later-blue?style=flat-square)](LICENSE)
[![Version: 0.6.1](https://img.shields.io/badge/version-0.6.1-e9bc4c?style=flat-square)](https://github.com/LicoLand/Lico-CLI/releases/latest)
[![Rust: 1.95.0](https://img.shields.io/badge/rust-1.95.0-3a2d84?style=flat-square)](rust-toolchain.toml)

Lico CLI is the standalone command-line client and native Rust engine behind the `lico` program and its process entry points. It owns the Rust workspace for [Lico](https://lico.chat/): the client kernel, local state and conversation stores, agent adapters, model catalog and quota inspection, gateways, workflow and collaboration runtimes, and publishable crates.

The Flutter desktop client lives in [Lico](https://github.com/LicoLand/Lico) ("Lico Desktop"), which runs the `lico` binary out of process over standard JSON-RPC 2.0 NDJSON (`lico serve --stdio`) and symmetric JSON subcommands (`lico <subcommand> --json`). See [the Desktop process contract](docs/CLI-JSONRPC-CONTRACT.md) for framing, methods, streaming notifications, cancellation, and `--exclusive-data-home` operations.

## Installation

Download the latest release archive and its `.sha256` digest from [GitHub Releases](https://github.com/LicoLand/Lico-CLI/releases/latest), verify the checksum, and place `lico` on your `PATH`:

```sh
shasum -a 256 -c licoup-0.6.1-aarch64-apple-darwin.tar.gz.sha256
tar -xzf licoup-0.6.1-aarch64-apple-darwin.tar.gz lico
```

If you already installed Lico Desktop on macOS, you can also expose the bundled `lico` CLI directly from **Settings** inside the desktop app.

## Quick Usage

```sh
lico --version
lico commands --json
lico targets scan --json
lico statistics token usage report --json
lico migrate status --json
lico conversation serve --stdio
```

Local and installed runs use the saved location or `~/.lico-up` by default. Use `licoup --data-home <dir> <command>` for a separate data store. The argument takes priority over `LICOUP_HOME` and its published alias `LICOUP_PORTABLE_DIR`. Automated tests use a fresh temporary directory with mode `0700` on Unix.

## Layout

| Path | Contents |
| --- | --- |
| `crates/` | Workspace member crates, including `licoup` (the `lico` binary and `rlib`/`cdylib`/`staticlib` host library), `lico-catalog-convergence`, conversation/workflow stores, gateways, and agent adapter crates. |
| `schemas/` | Canonical bridge and extension contract schemas owned by this repository (`client_bridge`, `extensions`, `subagent_mcp`). |
| `components/` | Optional standalone feature workspaces (`analytics`, `endpoint-collaboration`), each with its own lockfile. |
| `sdk/` | Standalone SDK sources outside the root Cargo workspace (`agent-adapter` Python SDK and samples). |
| `docs/` | [Architecture, protocol, and module documentation](docs/README.md) plus [the JSON-RPC 2.0 stdio contract](docs/CLI-JSONRPC-CONTRACT.md). |
| `tests/` | Integration, contract, smoke, and end-to-end suites for the CLI and helper binaries. |
| `tools/` | Rust workspace checks, codegen, adapter standards checks, and release archive packaging (`tools/scripts/package-cli-release.mjs`). |

## Binaries

| Binary | Declared by | Role |
| --- | --- | --- |
| `lico` | `crates/licoup` | Complete native client program: CLI commands (`lico <subcommand> --json`), JSON-RPC 2.0 stdio host (`lico serve --stdio`), Lico Agent runtime (`lico agent run`), Private Gateway service (`lico gateway run`), Subagent MCP stdio server (`lico mcp stdio`), resource and usage scanners (`lico resource scan`), Cross-device [Cordinary](https://cordinary.org/) pairing (`lico devices …`), and client update runner (`lico update …`). |
| `lico-subagent-mcp` | `crates/licoup-public-gateway` | Standalone Subagent MCP service program. |
| `lico-telegram-channel` | `crates/licoup-public-gateway/entry` | Telegram communication channel entry point. |
| `lico-agent-lico-agent` | `crates/licoup-agent-lico-agent` | First-party Lico Agent extension-package helper binary (`org.licoland.adapter.lico-agent`). |

## Build and Verify

Toolchain: Rust `1.95.0` (see [`rust-toolchain.toml`](rust-toolchain.toml), edition 2024). Release builds use `panic = "abort"`, LTO, and `codegen-units = 1`.

```sh
cargo build --locked --release -p licoup --bin lico
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Release Archives

`node tools/scripts/package-cli-release.mjs` builds a deterministic USTAR `.tar.gz` archive (`licoup-<version>-<target>.tar.gz`) with host filesystem paths remapped out of the binary and emits a companion `<archive>.sha256` file. Each archive contains two entries:

- `lico` (`lico.exe` on Windows)
- `contract.json` (`cliVersion` and `target`)

Standalone releases include `licoup-update-manifest.json`, the archives it
lists, and their companion `.sha256` files. The CLI verifies the manifest's
Ed25519 signatures against its embedded public keys, checks expiry and
sequence, and verifies the selected archive against the signed digest. An
archive checksum alone does not authorize an update.

Windows standalone `self-update --check` is supported; **live install is not
supported on Windows yet**. Install the Windows release manually. Stable
standalone installs never select a prerelease, including from a local manifest.

Published macOS releases target `aarch64-apple-darwin` and are pinned by version and SHA-256 digest in [Lico Desktop](https://github.com/LicoLand/Lico).

### Desktop release interop tests (never ship)

From the CLI worktree, build a verifier for one isolated fixture:

```sh
umask 077
cargo run --locked -p licoup --example build-interop-verifier
```

The last stdout line is JSON: `verifier` and `signers` are absolute paths to
`licoup-interop-test-only` and `interop-test-signers.json` in a fresh
`build/interop-test-only-*/` directory. The build uses a private scratch
checkout and Cargo target directory with the locked dependencies cached
locally. Only two freshly generated **public** Ed25519 keys are compiled
into this copy. Never install or distribute the verifier, log its seeds, or
upload either file as a release asset. Keep the pair together for one test
run; another build generates different keys.

The signer file has `testOnly: true`, `offlineRootKeyId` and
`onlineSigningKeyId`. Look up each role as `keys[keyId]`: `seedBase64` is its
raw 32-byte private seed and `publicKey` its raw 32-byte public key, both
standard base64. Set the desktop manifest's `releaseTrackPolicy` IDs from
this file. For example, a Node fixture can import either signer with:

```js
const { seedBase64, publicKey } = signers.keys[signers.offlineRootKeyId];
const b64url = s => Buffer.from(s, 'base64').toString('base64url');
const key = createPrivateKey({ format: 'jwk', key: {
  kty: 'OKP', crv: 'Ed25519', d: b64url(seedBase64), x: b64url(publicKey),
} }); // createPrivateKey from node:crypto
```

Sign the same canonical UTF-8 payload with each role (compact JSON with
recursively sorted object keys, omitting the top-level `signatures`).
Entries carry `keyId`, `algorithm: "Ed25519"` and standard-base64 `signature`.
Use the **desktop** manifest schema, not the standalone CLI release manifest.

Copy the verifier to `$APP/Contents/MacOS/lico` in a disposable `.app`.
Set `CFBundleShortVersionString` and `LicoReleaseTrack` as strings in its
`Contents/Info.plist`. With fresh private `HOME`, `LICOUP_HOME` and a
writable per-case `STATE` directory, invoke the **copied** executable:

```sh
"$APP/Contents/MacOS/lico" update check --source local \
  --manifest-path "$MANIFEST" --state-root "$STATE" \
  --target-release-track "$TRACK" --json
```

If the signed policy requires revocations, also pass `--revocation-path FILE`
with a matching offline-signed list. Omitted target track means **stable**:
stable → nightly is forbidden; nightly → stable and nightly → nightly are
allowed. For `updateAvailable: true`, use an eligible newer version and a
matching artifact (`macos-arm64` on Apple Silicon); stable manifests cannot
contain prereleases. Desktop check can write `active-artifact-receipt.json`
under `STATE`; it does not use the standalone install checkpoint. No
`--public-keys-path` flag is needed or supported. As a negative control,
change an artifact digest after signing, without re-signing.

## License

AGPL-3.0-or-later. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
