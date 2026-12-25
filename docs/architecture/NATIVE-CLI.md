# Native CLI

| Reference | Owner |
| --- | --- |
| Simplified Chinese | [NATIVE-CLI.zh-CN.md](NATIVE-CLI.zh-CN.md) |
| Architecture | [Architecture index](README.md) |
| Native frames and client transport | [Client-native interaction](CLIENT-NATIVE-INTERACTION.md) |
| Canonical Conversation | [Conversation domain](CONVERSATION-DOMAIN.md) |
| Subagents MCP adapter | [Subagent MCP](../protocols/subagent-mcp.md) |

This document owns the local native CLI entry and its discovery behavior.
`lico` is the primary local facade for the native core. It admits commands,
starts or connects to the native host, and presents results without Flutter.
Flutter and the independent MCP process are clients of that native boundary.
The CLI does not replace direct approval, membership admission, platform
authentication, or protected-effect checks in the core.

## Discover and invoke

```sh
lico help
lico commands
```

Help and the `licoup.cli-catalog/v1` JSON catalog come from the same command
registry used for admission. The catalog includes exact command paths,
positional argument kinds, option kinds, required and repeatable options,
option constraints, and help text. Its `rpc.methods` list comes from the
native method registry. There is no separately maintained command list.

Use a listed command directly. Body-bearing commands accept `--stdin-json true`
to read one JSON object from private standard input. Keep user content and
credentials out of shell arguments and shell history.

```sh
lico conversation execute --stdin-json true < request.json
lico strategy execute --stdin-json true < request.json
lico subagents execute --stdin-json true < invocation.json
```

`conversation execute` and `strategy execute` use the durable native host by
default, including work that continues after the invoking CLI exits. Their
single-result JSON bodies preserve the native operation result. The
`conversation execute --require-running-host` option connects only to an
existing host and fails without creating local state when none is available.
Typed `conversation list` and `conversation get` use the same host and retain
their application envelope. Conversation schemas and actions remain owned by
the Conversation domain.

## Persistent methods and streams

Any method in `lico commands` → `rpc.methods` is callable through:

```sh
lico rpc call METHOD --stdin-json true < params.json
```

The body is the method's `params` object. `rpc call` writes complete JSON-RPC
2.0 lines: progress notifications followed by one response. For bidirectional
clients launch `lico serve --stdio`. The binary supervises the durable host.
The [Desktop contract](../CLI-JSONRPC-CONTRACT.md) defines the method catalog,
IDs, progress and cancellation, and the dedicated data-home process.

The local `agent.conversation.execution` stream inspects one exact dispatch.
Its record ownership, cursor and observation contract is defined by
[Local execution inspection](CONVERSATION-DOMAIN.md#13-local-execution-inspection).

## Independent MCP process

The local [model registry](MODEL-REGISTRY.md) owns public model-directory
refresh and canonical identity. Its commands are not remote MCP operations.

`subagents catalog` exposes the native caller and operation schemas;
`subagents execute` admits a local invocation with `name`, `arguments`, and
`caller`. Caller scope is checked by the native Subagents domain.
`mcp start`, `stop`, `reload`, and `status` manage the independent MCP process.
Development `start` and `reload` accept `--binary` for an explicit MCP
executable. The MCP adapter's narrower remote exposure is owned by its
[protocol document](../protocols/subagent-mcp.md).

## Implementation owners

| Concern | Source |
| --- | --- |
| Admission, help, and command catalog | `crates/licoup/src/ffi/commands/mod.rs` |
| RPC method registry | `crates/licoup/src/contracts/conversation_protocol.rs` |
| CLI request projection | `crates/licoup/src/ffi/commands/native_rpc.rs` |
| Native host frames and stream output | `crates/licoup/src/platform/conversation_host_client.rs` |
| Native executable and host startup | `crates/licoup/src/bin/licoup.rs` and `bin/licoup/conversation_host.rs` |
| Local Subagents and MCP lifecycle commands | `crates/licoup/src/ffi/commands/subagents.rs` |
| Local Subagents invocation and caller admission | `crates/licoup/src/domain/subagents/local.rs` |

## Custom operation properties

The accepted customization boundary extends the existing native catalog and tool
contracts. Custom properties have a namespace, type, default and capability-version
boundary. They cannot override the actor, authorization, idempotency identity or
canonical state. Unknown or invalid tool input receives a typed admission error;
ordinary Agent text remains original text, even when it resembles JSON. This is a
constraint on future catalog extensions, not a new customization command.
