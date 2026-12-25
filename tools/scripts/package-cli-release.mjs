// Build the two-member USTAR contract consumed by the desktop packager.
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { gzipSync } from 'node:zlib';

const root = fileURLToPath(new URL('../../', import.meta.url));
const targetCatalogPath = path.join(root, 'crates/licoup/resources/cli-release-targets.json');

function loadReleaseTargets() {
  const doc = JSON.parse(readFileSync(targetCatalogPath, 'utf8'));
  if (doc.schemaVersion !== 'licoup-cli-release-targets-1' || !Array.isArray(doc.targets)) {
    throw new Error('invalid CLI release target catalog');
  }
  return doc.targets;
}

function releaseBuildEnv() {
  const env = { ...process.env };
  const inherited = env.CARGO_ENCODED_RUSTFLAGS
    ? env.CARGO_ENCODED_RUSTFLAGS.split('\x1f').filter(Boolean)
    : (env.RUSTFLAGS ? env.RUSTFLAGS.trim().split(/\s+/u).filter(Boolean) : []);
  delete env.RUSTFLAGS;
  const home = os.homedir();
  const cargoHome = env.CARGO_HOME || (home ? path.join(home, '.cargo') : '');
  const rustupHome = env.RUSTUP_HOME || (home ? path.join(home, '.rustup') : '');
  const resolvedRoot = path.resolve(root);
  const realRoot = realpathSync(resolvedRoot);
  // Ordered general -> specific because rustc evaluates --remap-path-prefix
  // rules in reverse order (later flags win).
  const pairs = [
    [home, '/builder'],
    [cargoHome, '/cargo'],
    [rustupHome, '/rustup'],
    [resolvedRoot, '/workspace'],
    [realRoot, '/workspace'],
  ];
  const seen = new Set();
  const remaps = [];
  for (const [from, to] of pairs) {
    if (!from || seen.has(from)) continue;
    seen.add(from);
    remaps.push(`--remap-path-prefix=${from}=${to}`);
  }
  env.CARGO_ENCODED_RUSTFLAGS = [...inherited, ...remaps].join('\x1f');
  return env;
}

function assertNoHostPaths(bytes) {
  const resolvedRoot = path.resolve(root);
  const realRoot = realpathSync(resolvedRoot);
  const home = os.homedir();
  for (const forbidden of new Set([resolvedRoot, realRoot, home].filter((v) => v && v.length > 1))) {
    if (bytes.includes(Buffer.from(forbidden, 'utf8'))) {
      throw new Error('CLI release binary contains host filesystem path material');
    }
  }
}

function buildBinary(target) {
  // Ask Cargo for its actual artifact rather than assuming a target-dir.
  const run = spawnSync('cargo', [
    'build', '--locked', '--release', '-p', 'licoup', '--bin', 'lico',
    '--target', target, '--message-format=json-render-diagnostics',
  ], {
    cwd: root,
    env: releaseBuildEnv(),
    stdio: ['ignore', 'pipe', 'inherit'],
    encoding: 'utf8',
    maxBuffer: 16 * 1024 * 1024,
  });
  if (run.error) throw run.error;
  if (run.status !== 0) throw new Error('CLI release build failed');
  for (const line of run.stdout.trim().split('\n')) {
    const event = JSON.parse(line);
    if (event.reason === 'compiler-artifact' && event.target.name === 'lico' &&
        event.target.kind.includes('bin') && event.executable) return event.executable;
  }
  throw new Error('Cargo did not report a lico executable');
}

function member(name, bytes, mode) {
  const h = Buffer.alloc(512);
  const octal = (offset, length, value) => {
    const field = value.toString(8);
    if (field.length >= length) throw new Error('member exceeds USTAR field width');
    h.write(field.padStart(length - 1, '0'), offset, 'ascii');
  };
  h.write(name, 0, 'ascii');
  octal(100, 8, mode);
  octal(108, 8, 0); // uid
  octal(116, 8, 0); // gid
  octal(124, 12, bytes.length);
  octal(136, 12, 0); // mtime
  h.fill(0x20, 148, 156);
  h.write('0', 156);
  h.write('ustar\0' + '00', 257, 'ascii');
  octal(148, 7, h.reduce((sum, b) => sum + b, 0));
  h[154] = 0; // six octal digits, NUL, space
  return [h, bytes, Buffer.alloc((512 - bytes.length % 512) % 512)];
}

function main() {
  const { values } = parseArgs({ options: {
    binary: { type: 'string' }, target: { type: 'string' }, 'out-dir': { type: 'string' },
    'desktop-only': { type: 'boolean' },
  } });
  const releaseTargets = loadReleaseTargets();
  const entry = values.target
    ? releaseTargets.find((item) => item.targetId === values.target)
    : releaseTargets.find((item) => item.nodePlatform === process.platform && item.nodeArch === process.arch);
  if (!entry || (values['desktop-only'] && !entry.desktopBundled)) {
    throw new Error('unsupported CLI release target');
  }
  const target = entry.targetId;
  const { productVersion: cliVersion } = JSON.parse(readFileSync(path.join(root, 'tools/cli-version.json'), 'utf8'));
  if (!/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/u.test(cliVersion)) throw new Error('invalid CLI release version');
  const name = entry.executableName;
  const bytes = readFileSync(values.binary ?? buildBinary(target));
  if (!bytes.length) throw new Error('empty CLI release binary');
  if (!values.binary) assertNoHostPaths(bytes);
  const contract = Buffer.from(`${JSON.stringify({ cliVersion, target })}\n`);
  const archive = gzipSync(Buffer.concat([
    ...member(name, bytes, 0o755), ...member('contract.json', contract, 0o644), Buffer.alloc(1024),
  ]), { level: 9 });
  archive[9] = 255; // canonical gzip OS byte across build hosts
  const sha256 = createHash('sha256').update(archive).digest('hex');
  const dir = path.resolve(values['out-dir'] ?? path.join(root, 'build/cli-release'), `v${cliVersion}`);
  mkdirSync(dir, { recursive: true });
  const filename = `licoup-${cliVersion}-${target}.tar.gz`;
  const archivePath = path.join(dir, filename);
  writeFileSync(archivePath, archive);
  writeFileSync(`${archivePath}.sha256`, `${sha256}  ${filename}\n`);
  console.log(JSON.stringify({ ok: true, cliVersion, target, archivePath, sha256 }));
}

try {
  main();
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
