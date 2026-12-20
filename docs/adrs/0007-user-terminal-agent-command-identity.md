# ADR-0007: Agent executable resolution

## Implemented contract

The CLI obtains a bounded login-shell environment snapshot once per process.
If capture fails it uses the process environment. The shared implementation is
exposed through `licoup-agent-targets::platform::user_shell_environment`.
Ordinary discovery prefers the terminal search path, followed by the declared
scan directories. Discovery does not recursively traverse those directories
or execute a candidate to establish its presence.

Codex uses a saved manual executable when configured. Automatic resolution
prefers the official ChatGPT desktop bundle, then the terminal search path,
supplementary manifest locations and the cached runtime route. On macOS the
nested executable takes precedence over the bundle's shell launcher. An
explicit standalone binary remains unchanged.

Trusted launches apply the shell snapshot before per-invocation overrides.
Capability and model probes that use the restricted runner keep its sanitized
environment. A discovered candidate is not evidence of a working session or
a signed-in account.

## Verification

Run `cargo test -p licoup-agent-targets` to exercise synthetic home paths,
bundle precedence, denied paths and per-target scan rules.
