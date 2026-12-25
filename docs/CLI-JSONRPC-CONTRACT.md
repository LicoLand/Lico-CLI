# Desktop process contract

Launch the installed `lico` executable directly with `--owner-pid <pid> conversation serve --stdio`.
Use `--data-home <dir>` before the command for a dedicated store. Relative paths
resolve against the launch directory. The explicit root takes priority over the
compatibility inputs `LICO_HOME`, `LICOUP_HOME`, `LICOUP_PORTABLE_DIR`, the saved locator and
`~/.lico-up`, in that order. Managed roots cannot change the saved location.
Standalone launches may omit the owner. These are process arguments, not RPC
command options. The same arguments apply to one-shot commands. Automated tests
must use fresh temporary stores (`0700` on Unix), never the default directory. Do not interpolate a shell command. A
missing directory is created privately (0700 on Unix). The process owns host
discovery and startup. Desktop need not start a daemon, run an upgrade, or wait
for either a first response or a store check before rendering its first frame.

## Framing and lifetime

Both pipes carry UTF-8 NDJSON: one JSON-RPC 2.0 object per line, flushed
individually. Stderr is diagnostic, not protocol. There are no batches in this
stream profile. Supply an object for `params` (omit it for `{}`). Use a unique
string or integer `id` per outstanding call. Responses preserve its JSON type.
Omit `id` to send a notification; it gets no response, including on method or
parameter failure. An invalid envelope is not a notification.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"state.get","params":{"collection":"settings"}}
{"jsonrpc":"2.0","id":1,"result":{"ok":true,"collection":"settings","document":{"collection":"settings","schemaVersion":"v0.0.1:schema:definition-1","items":[]}}}
{"jsonrpc":"2.0","id":"q","method":"cli.execute","params":{"args":["catalog","list","--params","{\"partitionKey\":\"local\"}","--json"]}}
```

Dispatch on `id` for responses, not arrival order. Exactly one of `result` and
`error` is present. Errors have `{code:number,message:string,data:{code:string,...}}`.
Codes are −32700 (parse), −32600 (request), −32601 (method), −32602 (params),
−32603 (internal), and −32000 (application). When an ID cannot be recovered
the response ID is `null`. Typed domain errors may carry `stage`, `component`,
`retryable`, `recovery` and `presentationArgs` in `data`. Some application
operations return a decision such as `{ok:false,...}` inside **result**; a
successful RPC exchange alone is not evidence that an operation succeeded.

Stream output has no `id`, `result`, `error`, `kind`, or `workflowId`:

```jsonl
{"jsonrpc":"2.0","method":"licoup.stream.event","params":{"requestId":"watch","topic":"catalog","sequence":1,"event":{"observed":false,"uiObservedRevision":-1}}}
```

Route by `params.requestId`. `sequence` starts at 1 for that observer and orders
notifications, not responses. `topic` is `conversation` or `catalog`; `event`
is the owning domain's JSON. The final result/error uses the original request
ID, with no response sequence. Keep reading stdout while sending other calls.
An execution cursor in the event is a durable replay position; the transport
sequence is not. Disconnecting an observer does not cancel its Agent. Frames
are bounded individually (16 MiB); there is no total conversation-size limit.
An oversized event retains its notification, request ID, topic and sequence;
its payload becomes `{"event":"licoup.stream.omitted","code":"event_too_large"}`.
This is a gap, not completion. An oversized terminal result is an RPC error
with `data.code = "response_too_large"`.

## Methods

`?` marks optional fields below. Unless indicated, the result is the
operation's JSON document, not a stdout string or a second transport envelope.
`lico commands --json` returns the installed inventory in `rpc.methods` and
the command schemas in `commands`.

| Method | `params` | `result` or observation |
|---|---|---|
| `cli.execute` | `{args:string[]}` (CLI tokens, no executable or shell) | `{exitCode:0,json:<command result>}` on success; admission/execution failure is an RPC error. |
| `rpc.ping`, `system.ping` | `{}` | `{ok:true,protocol:"jsonrpc-2.0"}` |
| `rpc.cancel`, `$/cancelRequest` | `{id:<original ID>}` on the same connection | `{cancelled:boolean}`; stops a catalog subscription or requests cancellation of an in-flight send. A missing/completed ID is not a successful cancel. |
| `shutdown` | `{host?:boolean}` | `{status:"shutdown",host_stop_requested:boolean}`. Omit `host` for ordinary disconnect; `host:true` asks the shared host to drain. |
| `state.get` | `{collection}` | `{ok,collection,document}`. A missing collection reads as empty; extra document fields survive. |
| `state.set` | `{collection,document:object}` | `{ok,collection,document,activity}`. Replaces the named document; not a merge. |
| `catalog.status` | `{}` | Catalog engine state. |
| `catalog.list` | `{partitionKey}` | `{ok,reasonCode,tools,...}`; revision fields identify the snapshot. |
| `catalog.refresh` | `{partitionKey,sourceRevision,catalogRevision,audienceRevision,tools?:[{name,...}]}` | `{outcome,partitionKey,snapshot?,retained?}` |
| `catalog.invalidate` | `{sourceRevision,catalogRevision,audienceRevision,affectedPartitions?:string[],partitionKey?,reasonCode?}` | `{acceptedPartitionKeys,pendingCount}` |
| `catalog.reconnect` | `{}` | `{reconnectFence,lastKnownAudienceRevision,pendingInvalidationCount}` |
| `catalog.purge` | `{partitionKey?}` | `{removed,partitionKey}` or `{purged:true}` |
| `catalog.observe` | `{partitionKey,subscribe?:boolean}` | `{observed,uiObservedRevision}` once, or with `subscribe:true` the same document as the first notification, then `{changed:true}` when another request changes the catalog in the same host (including one-shot CLI requests). Changes can be coalesced. Re-read the partition. Cancellation completes the subscription with `{cancelled:true}`. |
| `catalog.receipt` | Strings `target,platform,runtime,sourceDigest,negotiatedCapability,opaquePartitionKey,catalogRevision,cacheDigest,cohortOutcome,restartReasonCode`; integers `sourceRevision,audienceRevision,appliedRevision,uiObservedRevision`; boolean `restartOk`; optional `observedAt` | Official client receipt. |
| `client.conversation.execute` | `{action,...actionFields}`; e.g. `{action:"conversation.list",includeArchived:false}` | Conversation application envelope (`ok` plus action `result` or `error`). |
| `strategy.execute` | `{action,...actionFields}`; e.g. `{action:"strategy.definition.list"}` | Strategy service decision for that action. |
| `agent.conversation.open`, `.history`, `.capabilities`, `.cleanup` | `{agent,...adapterFields}`; use the adapter's session identity for history/cleanup | Native open, history, capability or cleanup result respectively. |
| `agent.conversation.send`, `.dispatch` | `{agent,text,sessionId?,conversationId?,membershipId?,...adapterFields}` | Send: progress then final adapter result. Dispatch: `{ok:true,accepted:true,turnHandle,conversationId,membershipId}`; work continues independently. |
| `agent.conversation.stream` | Native stream params, including `agent` and adapter session selector | Conversation notifications then final operation result. |
| `agent.conversation.active` | `{agent?,sessionId?,conversationId?,waitForChangeMs?}` | `{turns:[{turnHandle,conversationId,membershipId,agent,sessionId,turnId,highWater}]}` |
| `agent.conversation.attach` | `{turnHandle,conversationId,afterCursor?}` | Replays public progress after cursor and observes the turn until terminal. |
| `agent.conversation.execution` | `{turnHandle,conversationId,membershipId,afterCursor?}` | Local execution records and readiness notifications, then status/cursor. Private diagnostic content: do not publish or log it. |
| `agent.conversation.execution.detach` | `{turnHandle,conversationId,membershipId,requestId}` | `{detached:boolean}`; identifies the execution observer on **this connection**, not the Agent. |
| `agent.conversation.cancel`, `.steer` | `{turnHandle,conversationId,...}`; steer also supplies the adapter's steering content | Native cancellation or steering decision. |
| `agent.conversation.stop` | Durable stop identity such as `{turnHandle,conversationId}` | Owner's manual stop decision. |
| `agent.conversation.force.preview`, `.force.confirm` | Preview `{scopeId?}`; confirm `{scopeId,confirmationToken,confirmed:boolean}` | Scope candidates or preview; confirmation revalidates scope and reports `status` and `signalled`. |
| `selection.matrix` | `{agent,params?:object}` | `{matrix}` |
| `selection.policy.get`, `.adopt`, `.supersede`, `.revoke` | Get `{}`; adopt/supersede `{revision:{revisionId,provenance,parentRevisionId?,preferences?}}`; revoke `{revisionId}` | `{policy}` with current `revisionName` and binding. |
| `targets.scan` | `{targetIds?:string[],modelCatalogTargetIds?:string[]}` | Native accessible-environment scan. |
| `targets.add` | `{target,label?,kind?,location?,runtimeConnection?}` | Added target result. |
| `gateway.credentials.create`, `.update` | Create `{provider,label,apiKey,leaseDays?}`; update `{credentialId,label?,extendDays?}` | Credential inventory, never the key. Use private pipes. |
| `data.home.status` | `{}` | `{status:"available",previousRootAvailable:boolean,previousRootPath:string|null}`. |
| `data.home.relocate` | `{destinationParent,confirmed:true}` | `{status:"relocated",previousDataHome,dataHome}` |
| `data.home.recover` | `{dataHome,confirmed:true}` | `{status:"recovered"}` |
| `data.home.cleanup` | `{expectedPreviousRootPath,confirmed:true}` | `{status:"previous_root_trashed"}` |

Shortened method names in a row reuse the full prefix of its first name.
`catalogRevision` is a string; source and audience revisions are integers.
The adapter, conversation and strategy action documents remain owned by their
respective application ports. Do not pass a client-selected data root per call.

### Dynamic Room

Use `client.conversation.execute` with an `action` below, or pass the same
object on stdin to `lico conversation execute --stdin-json true --json`.

- The reserved group `lico-group-default` is named `Prism`. An empty bootstrap
  can adopt the newest populated Prism group on open. Existing messages and
  room activity prevent replacement. Archive resets the reserved group and
  its shared board in place.
- `conversation.message.post` accepts `mentions`, an optional array of objects
  with `agentId` and optional `displayName`, `model` and `reasoningEffort`.
  The message keeps its original text and attachments. Its
  `dynamic-room.user-mentions` metadata records the admitted memberships
  and per-turn selections. `conversation.dispatch.after-post` merges those
  targets with typed mentions, dispatching each once for this message only.
  These choices never update the saved profile or designated Assistant.
  A blank effort leaves the native setting untouched. If a selected member
  is already running, an explicit model or effort waits for the next turn
  boundary rather than being dropped by a text-only steer.
- `conversation.room.capabilities` returns a closed `flr.catalog.v1` document
  at `/result` of the application envelope. The same seventeen tool schemas
  are available through `lico mcp stdio --caller <provider>` and the
  optional public gateway: eight observers (`roster`, `blackboard_read`,
  `run_status`, `runs_list`, `wait`, `sandbox_inspect`, `context_search`,
  `context_slice`) marked `effect: false`, and nine mutators (`summon`,
  `run_cancel`, `run_approve`, `sandbox_prepare`, `sandbox_verify`,
  `sandbox_promote`, `sandbox_discard`, `blackboard_write`,
  `blackboard_patch`) marked `effect: true`. The catalog tags every entry with
  `control: false`. Room effects require the active Assistant's conversation
  and membership scope. Only observers are replayable.
- `conversation.room.blackboard.read` takes `conversationId` and returns
  `conversationId`, `content`, `revision`, `updatedByMembershipId`,
  `updatedAtUnixMs` and `sections`. An unwritten board has empty text,
  revision zero, null author and timestamp, and no sections. `sections` is
  ordered by key; each entry has `key` (`[A-Za-z0-9_.:-]{1,128}`), `content`
  (`null` for a tombstone) and `revision`. `conversation.room.blackboard.write`
  accepts `content` (up to 32,768 UTF-8 bytes, no NUL) or `clear:true`, plus
  optional `authorMembershipId` and `expectedRevision`; a whole-board write
  replaces base text and tombstones the live sections.
  `conversation.room.blackboard.patch` takes `conversationId`, `key` and
  either `content` or `remove:true` (not both), plus optional
  `expectedSectionRevision` and `expectedRevision` for independent section and
  global compare-and-swap. Success returns the updated board and `ok:true`.
  The rendered board (base text, active section headers and contents) is
  bounded to 32,768 UTF-8 bytes. Oversized writes return
  `blackboard_too_large`; stale global revisions return
  `blackboard_revision_conflict`; stale section revisions return
  `blackboard_section_conflict`. Active MCP members can read only their own
  room. Only its designated Assistant (or a live delegated run patching only
  its own `run:<runId>` section) can write through MCP. The local owner can
  edit directly. Nonblank notes accompany summons and direct turns as
  context, not stored message text.
- `conversation.room.roster` optionally filters sandboxes by `conversationId`.
  Its `licoup.dynamic-room.roster.v1` result includes local `specialists`,
  `quotaSnapshots`, and `sandboxes`. Each model has `id`, `tier` and
  `sandboxOptional: true`, plus `reasoningEfforts` when available. The default
  reads local settings, vendor caches and retained quota. `refreshModels: true`
  also queries installed OpenCode and Devin model lists (eight seconds per
  target). Empty catalogs stay empty; built-in metadata enriches discovered
  models only. Configuration presence is not evidence of authentication.
- `conversation.subagent.admit` accepts `conversationId`, `callerMembershipId`,
  `agentId`, optional `preferredModel`, `preferredReasoningEffort`,
  `preferredPermissionMode` and absolute `workingDirectory`. It returns the
  existing or new `membershipId`. `conversation.subagent.binding.set` takes
  the conversation and membership IDs plus `runtimeSessionId` or `workingDirectory`.
  Changing directory invalidates the old native session.
- `conversation.room.summon` takes `conversationId`, `agentId` and `prompt`.
  Optional inputs are `displayName`, `model`, `reasoningEffort`, `timeoutMs`,
  `permissionMode`, `workingDirectory`, `sandboxId`, `readOnly`, `freshSession`,
  `dryRun`, `sourceEventIds`, `posture` (`workcard` by default, `speech`, or
  `backstage`), `mode` (`await` by default, or `async`), `requestId` (up to
  128 UTF-8 bytes, actor-scoped idempotency), `verifyProfile` (trusted local
  profile ID), `allowBlocker` (only with `verifyProfile`) and `contextRefs`
  (up to 16 server-issued context references). Only text from referenced
  events in the same conversation is included, in request order. Worktrees
  are optional for every model. The default turn deadline is 600,000 ms;
  `timeoutMs: 0` explicitly disables it. `freshSession` skips resume and a
  successful writable direct turn replaces the prior binding. `readOnly`
  skips writable session reuse. Dry runs exercise admission and record events
  without starting an Agent. `dynamic-room.summon` and
  `dynamic-room.specialist-turn` metadata share a `summonId` and event
  correlation ID. Backstage events contain metadata only. A permission
  prompt, blocked turn or worktree scope violation produces
  `escalation: {kind, specialist, reason, requestedScope}` in both the result
  and specialist-turn metadata. Only explicitly addressed members and the
  designated Assistant can receive subsequent messages. `mode: "async"`
  returns `{runId, seatId, sessionId}` and records the run durably in
  `prism_runs`; it requires a running persistent conversation host and an
  active designated Assistant. Repeating an identical `requestId` returns the
  stored receipt; a different request with the same `requestId` fails with
  `prism_request_conflict`. Delegated runs propagate `PRISM_RUN_LINEAGE`,
  reject cycles (`prism_lineage_cycle`) and share the root run's remaining
  call allowance (`prism_budget_exhausted`). Governed summons (async mode,
  `verifyProfile` or `conversation.room.mcp`) require an already-running
  persistent host and fail with `persistent_conversation_transport_required`
  rather than auto-starting one.
- To limit Prism calls, place `{"prism":{"callBudget":8}}` in
  `<data-home>/client-state/prism.json` (private directory, file mode `0600`
  on Unix). The file is optional and limited to 4096 bytes. Without it, a
  root run gets 32 calls. The value must be an integer from 1 to 4294967295,
  including the root call. An invalid or insecure file blocks new root runs
  with `prism_budget_exhausted`. Changes apply only to new root runs.
  Request fields cannot increase the allowance. The Unix hook shim uses
  only `prism-hook.token` and `prism-hook.sock` in the selected data home's
  private `client-state/conversation-runtime` directory. Pass the same
  `--data-home` to the host and shim when overriding the default.
- `conversation.room.run.status` takes `conversationId` and `runId`, plus
  optional `includeTree` and `cursor` (only with `includeTree: true`). It is
  read-only and returns the run identity, state,
  posture, timestamps, optional `eventId`, `failureCode`, `escalation` and
  `capabilities` (`hooks`: `mounted | available | unavailable`,
  `descendants`: `observed | unverified | unsupported`,
  `context`: `bounded | unavailable`,
  `stop`: `native-veto | outer-only | unavailable`), a scrubbed bounded
  `output` only to the authorized run reader, and `nativeTree` when requested.
  While a native permission request is parked, that same Owner or current
  designated Assistant reader also receives `pendingApprovals` and the projected
  state `waiting-approval`. Each entry's `payload` carries an `approvalId`, the
  safe summary, `requestedTools` and `risk`. The host sets `risk` to `low` only
  when every requested tool is one it knows to read files or list and search a
  tree, and to `elevated` otherwise, including when no tool is named.
  The Owner's entries also carry the live `sessionId`, `turnId` and scoped
  callback needed for `agent.conversation.steer`. Resolve one by supplying
  `agent`, `sessionId`, `turnId`, `adapterCallbackTokenRef`, and
  `interactionResponse` (for example, `{"allow":true}`). The Assistant's entries
  leave those out; it answers with `conversation.room.run.approve`. Pending
  tokens are never persisted or exposed to other members.
  Unknown or unauthorized runs fail with `prism_run_not_found` or
  `prism_scope_denied`.
  The same readers receive `approvalDecisions`, the newest 16 settled requests
  of the run, oldest first. Each has `approvalId`, `summary`, `requestedTools`,
  `risk`, `requestedAtUnixMs`, `decidedAtUnixMs`, an `outcome` (`allowed`,
  `denied`, or `withdrawn` for an answer the run ended too soon to use) and
  `by`: `owner`, `assistant` with its `reason` and `feasibility`, or
  `permission-mode` with the `permissionMode` the Owner sent the run out with.
  `conversation.room.runs.list` and `conversation.room.wait` project both fields
  on their runs, and the wait's progress event that settled a request carries
  the same object as `decision`. Decisions live with the serving process and are
  not persisted.
- `conversation.room.run.approve` settles one parked request for the current
  designated Assistant. It takes `conversationId`, `runId`, `approvalId`,
  `decision` (`allow` or `deny`), a `reason` and, for an allow, the
  `feasibility`: how the request can be done safely (each at most 400 UTF-8
  bytes). An allow is accepted only for `risk: low`; anything else fails with
  `prism_approval_owner_required` and stays open for the Owner. A request that is
  gone or already answered fails with `prism_approval_not_found`. The Owner and
  delegated runs are refused with `prism_scope_denied`, so a decision marked
  `by: assistant` always came through this operation.
- `conversation.room.sandbox.prepare` takes `sourceDirectory`, optionally
  `conversationId`, `specialist` and `allowedPaths` relative to the source.
  It returns a detached `workingDirectory`, `sandboxId` and `baselineCommit`.
  The baseline includes tracked edits and untracked non-ignored files. Git
  worktrees isolate changes, not process privileges. Only use trusted
  repositories, specialists and verification programs.
- `conversation.room.sandbox.inspect` is read-only (`effect: false`) and takes
  `sandboxId` plus optional `conversationId`. It reports `changedFiles`,
  `diffStat`, `scopeViolations`, `patch`, `promotable` and `promoted` using a
  private temporary Git index and object alternates without writing to the
  worktree, source index or manifest. It never runs verification and rejects
  `verifyArgs` or `verifyCommand` (legacy CLI/JSON-RPC inspect-with-verify
  requests are treated as `conversation.room.sandbox.verify`; MCP rejects
  them before dispatch).
- `conversation.room.sandbox.verify` is effectful (`effect: true`) and takes
  `sandboxId`, optional `conversationId`, and trusted verification argv as a
  nonempty `verifyArgs` array, or `verifyCommand` as a program string (or argv
  array) plus optional `verifyArgs`. No shell is inserted. Verification runs
  with a bounded timeout and bounded captured output, recording
  `verification: {exitCode, ok, output, truncated, timedOut, snapshotChanged}`
  for the checked snapshot.
- `conversation.room.sandbox.promote` takes `sandboxId` and optional
  `conversationId`. It checks scope, verification when requested
  (`sandbox_verify_required` otherwise) and patch applicability before
  applying the binary diff. With a conversation it records
  `dynamic-room.sandbox.promoted`. `conversation.room.sandbox.discard` takes
  `sandboxId` and removes only the private worktree and its manifest.
- `conversation.room.context.search` and `conversation.room.context.slice`
  are read-only (`effect: false`) and take `conversationId`, `runId`, optional
  `nodeId`, `kinds` (nonempty unique subset of `user`, `assistant`,
  `tool-call`, `tool-result`), `maxBytes` (1,024–32,768; default 16,384) and a
  scoped `cursor`. Search requires a case-sensitive literal `query` (1–256
  bytes) and optional `limit` (1–50; default 10). Slice uses a zero-based
  half-open `[startIndex, endIndex)` range over the authorized canonical
  record vector before kind filtering (default start `0`, end `start + 50`,
  max span 200); `cursor` is mutually exclusive with explicit indices. Both
  operate only on the authorized run window, scrub credentials and private
  identifiers before matching or pagination, bound serialized UTF-8 output
  including escaping and continuation metadata to `maxBytes`, and fail with
  `prism_context_unavailable`, `prism_context_budget`,
  `prism_cursor_stale` or `prism_scope_denied` when the window cannot be
  authorized.

### Watching a turn without owning its lifetime

Use the `turnHandle`, `conversationId` and `membershipId` from an admitted
dispatch (or from `agent.conversation.active`). For public progress, call
`agent.conversation.attach` with the first two and `afterCursor`. For private
execution details, call `agent.conversation.execution` with all three and
`afterCursor`. A notification's `params.event.event` distinguishes
`agent.execution.record` from `agent.execution.ready`. A record includes
`cursor`, `partIndex`, `partCount` and `record:{id,kind,timestamp,cursor,rawText}`.
Advance the replay cursor only after consuming every part of the record.

To close just this observer, send `agent.conversation.execution.detach` with
the same three identities and `requestId` equal to the execution request ID
(as the original JSON value, not a quoted serialization). Expect two responses
in either order: `{detached:true}` for the detach request and the final
execution result for the original observer. That result contains `turnHandle`,
`conversationId`, `membershipId`, `cursor`, `status`, `terminalPayloadAvailable`,
`observationAvailable`, and on detach, `detached:true`. Detach does not stop the
turn. For an explicit stop, use `agent.conversation.cancel` with the turn scope,
or `rpc.cancel` with the in-flight `send` ID on its originating connection.

## CLI and exclusive operations

```sh
lico state get --collection settings --json
lico state set --collection settings --document '{"items":[]}' --json
lico state set --collection settings --stdin --json < document.json
lico catalog list --params '{"partitionKey":"local"}' --json
lico conversation execute --params '{"action":"conversation.list"}' --json
lico rpc call agent.conversation.active --stdin-json true < params.json
```

`--params` and `--input-json` supply the existing structured JSON input;
`--stdin-json true` reads one object from stdin. Positional state commands
remain available. `rpc call` emits NDJSON (including progress); ordinary
one-shot result commands return the JSON document. `cli.execute` covers JSON
commands, including target, device, skill, gateway and backup operations. Do
not embed external stdin markers, raw secret output (`gateway client-token`),
or another stream server in it. Use the named method for streamed sends or
credential input. Never put secrets on a process command line.

For `data.home.relocate/recover/cleanup` or `cli.execute` with `backup export`
or `backup import`, use a **separate** child with `argv = ["serve","--stdio",
"--exclusive-data-home"]`. Close other bridge connections before requesting
exclusive access. Send one request and close stdin. Use the normal child for
`data.home.status`. An environment-managed root cannot be relocated by changing
the saved locator.

## Retained usage reports

`agent-usage report` without `--agent` selects retained multi-agent scans
before applying `--limit`. If none are retained, it returns the available
single-agent or empty reports. `--agent` keeps the agent-specific view.
The portable ledger is under `client-state`; both scans and reports use its
own model registry when present, otherwise the sibling
`model-registry/catalog.json` in the same data home.

Both `agent-usage scan` and `agent-usage report` project each day's
`rawModelUsage` onto stable `modelTokenUsage` keys. Group by key, not
`displayName`. Historical identities and source-specific selector rules do
not populate live model pickers. Each model's `variants` keys join observed
effort, speed, context window and optional `fusion:<sidekick>` in that order
with `+`, omitting absent parts (for example `xhigh+fast` or `high+1m`).
Sum those buckets and `unattributedVariantUsage` to recover each counter.
Cached input is already included in prompt tokens. Unknown model names
retain their suffixes; floating routes stay in `Others`.

## Resource samples and update replacement

`resource-usage scan [--state-root <path>] [--client-pid <pid>]
[--targets-json <array>] --json` samples the host, client and Agents in one
pass. Over stdio use the same tokens with `cli.execute`:

```jsonl
{"jsonrpc":"2.0","id":"usage","method":"cli.execute","params":{"args":["resource-usage","scan","--client-pid","4242","--targets-json","[{\"target\":\"codex\",\"label\":\"Codex\"}]","--json"]}}
```

The command document (`result.json` over RPC) has `ok`, `schemaVersion:1`,
`generatedAt`, `host:{totalMemoryBytes:number|null}`, `client`, `agents`, and
`summary`. `client` is null for a missing or unspecified process; otherwise
it has `pid`, `name`, `rssBytes` and, when available, cumulative
`diskReadBytes` and `diskWriteBytes`. Agent summary totals exclude the separate
client sample. An explicit candidate list, even `[]`, skips rediscovery.
Without `clientPid` or `--client-pid`, only a live scan uses `--owner-pid` when set.

For `update apply`, pass `--gui-pid <pid>` to identify the client to wait for.
The same option is admitted through `cli.execute`; otherwise the updater uses
`--owner-pid`, then its parent. A candidate claims its receipt on normal
startup only after replacement; a rejected candidate leaves restoration to
the launcher.

## Signed updates

`update.status`, `update.check`, `update.download`, `update.verify`, and `update.apply`
mirror `lico update <action> --json`. Use camelCase CLI option names in RPC
params. Status and verify accept an optional absolute `dataRoot`; live apply
requires it. Without a track override the target is stable. `update.check`
accepts `force: true` (`--force`) to discard the GitHub release cache.

By default, the active receipt and release cache live under
`client-update/state` in the selected LicoUp data home. Downloads use
`client-update/staging` there. `stateRoot` (`--state-root`) replaces the
state directory and, unless `stagingRoot` (`--staging-root`) is also given,
places downloads in `client-update-staging` below that override. `dataRoot`
identifies the installation's live data for maintenance admission, not a
download location. On macOS the replacement bundle is expanded under that
live root and must be on the same volume as the installed application.

`cli.selfUpdate` mirrors `lico self-update [--check] [--force] [--repo owner/name]
[--manifest-path FILE] --json`.
Both operate on the running standalone `lico`, never a desktop-managed
bundle (`ok: false`, `error.code: desktop_managed`). `check` validates the signed
metadata and advances the local anti-replay checkpoint without downloading or
installing an executable. `force` requests fresh upstream metadata; it never
overrides signatures, expiry, sequence, version precedence, or release track.
An installed stable version cannot select a prerelease. A prerelease can move
to a newer prerelease or a newer stable version. Windows supports `--check`;
standalone live install returns `ok: false`, `error.code:
self_update_install_unsupported` before any fetch or install and must be done
manually. An omitted RPC id is a notification; an empty string is a request id
and receives one reply.

The default source is the latest `LicoLand/Lico-CLI` release's
`licoup-update-manifest.json`. This is a required release asset, generated
from the final archives using the [release signer](../README.md#release-archives).
The manifest contains `schemaVersion:
"licoup-cli-update-1"`, a positive integer `sequence`, RFC3339 `expiresAt`,
semver `version`, `artifacts`, and `signatures`. Each artifact has `targetId`
(Rust triple), `fileName` (`licoup-<version>-<targetId>.tar.gz`), byte `size`,
and hex `sha256`. Archives live in the `v<version>` release, or beside an
explicit local manifest. The supported tar members are the regular `lico`
(`lico.exe` on Windows) and optional packager `contract.json`.

Both trusted roles sign sorted-key compact UTF-8 JSON excluding the top-level
`signatures` field. Entries carry `keyId`, `algorithm: "Ed25519"` and base64
`signature`. Only the keys compiled into the CLI are trusted. Requests cannot override them or redirect the installation’s replay checkpoint. The trusted keys document names `offlineRootKeyId`
and `onlineSigningKeyId` and maps IDs to base64 public keys in `keys`. The two
roles must use different key material. Reusing a sequence is allowed only for
the same signed content, so install after check remains possible. The installation owns its lock and checkpoint in `.licoup-self-update` next to the executable; check therefore also needs write access there. The installed executable’s version is read under the installation lock.
