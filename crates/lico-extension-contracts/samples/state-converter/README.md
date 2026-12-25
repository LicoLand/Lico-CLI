# Example state converter (`org.licoland.example.state-converter`)

This independent extension sample demonstrates a package with a declared
`native-executable` converter. The CLI does not run the sample at startup or
during application updates.

- [`manifest.json`](manifest.json) names the package, the supported source and
  target formats, and the executable entry inside the payload.
- [`package-release.json`](package-release.json) describes the same format pair
  for a package index.
- [`converter/main.rs`](converter/main.rs) is the standalone, standard-library
  Rust implementation. The sibling [echo-agent](../echo-agent/manifest.json)
  illustrates a package that provides an Agent execution profile instead.

## Invocation

Compile the executable for the target platform, for example:

```sh
rustc --edition=2021 converter/main.rs -o licoup-sample-state-converter
```

Use a synthetic, read-only source and a separate writable target. Do not point
the sample at a live application data directory.

```text
licoup-sample-state-converter --source <source-dir> --target <target-dir> \
  --source-format <source-identity> --target-format <target-identity> \
  --result <result-file> [--resume]
```

The program copies the source's `client-state/*.json` documents into the
target. On `--resume` it continues in the same target rather than clearing it.
Check the exit status and the result document; a stopped process with no
complete result has not finished. A successful result has this shape:

```json
{
  "schema": "licoup.package-conversion-result.v1",
  "sourceFormat": "licoup-state-0.1.1",
  "targetFormat": "licoup-state-0.3.0",
  "complete": true,
  "convertedRecords": 2
}
```

## Verification

From the workspace root:

```sh
cargo test -p licoup-extension-contracts --test state_converter_sample
```

The [contract test](../../tests/state_converter_sample.rs) checks the packaged
declarations, compiles the standalone entry, runs it against temporary source
and target directories, and checks the receipt, source preservation and resume
behavior. No installation, release index or data-root migration command is
required.
