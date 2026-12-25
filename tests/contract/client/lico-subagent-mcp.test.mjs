import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const repoRoot = path.resolve(fileURLToPath(new URL("../../..", import.meta.url)));
const read = (path) => readFileSync(path, "utf8");
const schema = JSON.parse(read("schemas/subagent_mcp/subagent_mcp.schema.json"));

const TOOLS = [
  "lico_subagents_list",
  "lico_subagent_probe",
  "lico_subagent_delegate",
  "lico_subagent_continue",
  "lico_subagent_cancel",
  "lico_prism_roster",
  "lico_prism_summon",
  "lico_prism_run_status",
  "lico_prism_sandbox_prepare",
  "lico_prism_sandbox_inspect",
  "lico_prism_sandbox_verify",
  "lico_prism_sandbox_promote",
  "lico_prism_sandbox_discard",
  "lico_prism_blackboard_read",
  "lico_prism_blackboard_write",
  "lico_prism_blackboard_patch",
  "lico_prism_context_search",
  "lico_prism_context_slice",
  "lico_prism_runs_list",
  "lico_prism_wait",
  "lico_prism_run_cancel",
  "lico_prism_run_approve",
];

test("independent MCP freezes its protocol, identity, and twenty-two public operations", () => {
  assert.equal(schema.properties.protocolRevision.const, "2025-06-18");
  assert.equal(schema.properties.server.properties.version.const, "0.14.0");
  assert.equal(schema.properties.tools.minItems, TOOLS.length);
  assert.equal(schema.properties.tools.maxItems, TOOLS.length);
  assert.deepEqual(schema.properties.tools.prefixItems.map((item) => item.const), TOOLS);
});

function workspaceEdges() {
  const result = spawnSync("cargo",
    ["metadata", "--offline", "--no-deps", "--format-version", "1"], {
      cwd: repoRoot,
      encoding: "utf8",
      shell: false,
      stdio: ["ignore", "pipe", "pipe"],
      timeout: 60_000,
      maxBuffer: 64 * 1024 * 1024,
    });
  assert.equal(result.status, 0, `cargo metadata must succeed: ${result.stderr}`);
  const metadata = JSON.parse(result.stdout);
  const members = new Set(metadata.workspace_members);
  const workspace = metadata.packages.filter((entry) => members.has(entry.id));
  const byName = new Map(workspace.map((entry) => [entry.name, entry]));
  return {
    workspace,
    byName,
    edges: new Map(workspace.map((entry) => [entry.name, entry.dependencies
      .filter((dependency) => dependency.kind !== "dev" && dependency.kind !== "build")
      .map((dependency) => dependency.name)
      .filter((name) => byName.has(name))])),
  };
}

test("no kernel crate reaches the optional MCP payload, and the neutral engine stands alone", () => {
  const { workspace, edges } = workspaceEdges();
  const payload = "licoup-public-gateway";
  assert.ok(edges.has(payload), `${payload} is a workspace member`);

  // The crate is also the neutral library the kernel links for channel custody,
  // so crate-level edges are expected. What stays forbidden is the optional
  // `service` payload: every dependent must opt out of default features, so the
  // gated payload code is never linked into kernel or channel builds.
  for (const member of workspace) {
    if (member.name === payload) continue;
    for (const dependency of member.dependencies) {
      if (dependency.name !== payload || dependency.kind === "dev") continue;
      assert.equal(dependency.uses_default_features, false,
        `${member.name} reaches ${payload} with the default service payload enabled`);
    }
  }

  // Room tools share the neutral application contract, never the kernel.
  assert.deepEqual([...edges.get(payload)].sort(), ["licoup-application", "licoup-foundation"]);
  assert.deepEqual([...edges.get("licoup-application")], []);

  const owner = workspace.find((member) => member.name === payload);
  assert.deepEqual(owner.features.default, ["service"]);
  assert.deepEqual(owner.targets.find((target) => target.kind.includes("bin"))["required-features"], ["service"]);
});

test("the service is a package, and the package declares when it may run", () => {
  const manifest = JSON.parse(read("crates/licoup-public-gateway/package/manifest.json"));
  assert.equal(manifest.id, "org.licoland.feature.mcp");
  assert.equal(manifest.runtime.mode, "process");
  assert.equal(manifest.runtime.entry, "bin/lico-subagent-mcp");
  // On-demand is why nothing launches it at client startup: the package itself
  // says a caller starts it.
  assert.equal(manifest.activation, "on-demand");
  assert.deepEqual(
    manifest.profiles.flatMap((profile) => profile.capabilities),
    ["mcp-server.v1"],
  );
  assert.deepEqual(manifest.requires, [], "the package requires nothing");
});
