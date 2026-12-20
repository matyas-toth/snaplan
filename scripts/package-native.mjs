import { execFileSync } from 'node:child_process';
import { chmod, copyFile, mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));
const [target, output = 'dist'] = process.argv.slice(2);
const platforms = JSON.parse(await readFile(new URL('../npm/platforms.json', import.meta.url)));
const packageInfo = JSON.parse(await readFile(new URL('../package.json', import.meta.url)));
const platform = Object.hasOwn(platforms, target) && platforms[target];

if (!platform) {
  throw new Error(`usage: node scripts/package-native.mjs <target> [output], with target one of ${Object.keys(platforms).join(', ')}`);
}

const rustManifest = await readFile(new URL('../Cargo.toml', import.meta.url), 'utf8');
if (rustManifest.match(/^version = "([^"]+)"$/m)?.[1] !== packageInfo.version) {
  throw new Error('Cargo.toml and package.json versions differ');
}

const [os, cpu] = platform;
const name = `snaplan-${os}-${cpu}`;
if (packageInfo.optionalDependencies[name] !== packageInfo.version) {
  throw new Error(`optional dependency ${name} must match the release version`);
}
const directory = resolve(output, name);
const filename = os === 'win32' ? 'snaplan.exe' : 'snaplan';
await mkdir(resolve(directory, 'bin'), { recursive: true });
const binary = resolve(directory, 'bin', filename);
const buildRoot = resolve(root, process.env.CARGO_TARGET_DIR ?? 'target');
await copyFile(resolve(buildRoot, target, 'release', filename), binary);
await chmod(binary, 0o755);
await copyFile(resolve(root, 'LICENSE'), resolve(directory, 'LICENSE'));
const metadata = JSON.parse(execFileSync('cargo', [
  'metadata', '--format-version', '1', '--locked', '--filter-platform', target
], { cwd: root, encoding: 'utf8', maxBuffer: 16 * 1024 * 1024 }));
const dependencies = new Set(metadata.resolve.nodes.map(node => node.id));
for (const crate of metadata.packages) {
  if (!crate.source || !dependencies.has(crate.id)) continue;
  const source = dirname(crate.manifest_path);
  const notices = resolve(directory, 'licenses', `${crate.name}-${crate.version}`);
  const entries = await readdir(source, { withFileTypes: true });
  const files = entries.filter(entry => entry.isFile() && /^(LICENSE|COPYING|NOTICE)([._-]|$)/i.test(entry.name));
  if (files.length === 0) continue;
  await mkdir(notices, { recursive: true });
  for (const file of files) {
    await copyFile(resolve(source, file.name), resolve(notices, file.name));
  }
  if (os === 'win32' && crate.name === 'tun-rs') {
    const vendor = resolve(source, 'vendor');
    const wintun = (await readdir(vendor)).find(entry => entry.startsWith('wintun-'));
    if (!wintun) throw new Error('unable to locate the embedded Wintun license');
    await copyFile(resolve(vendor, wintun, 'LICENSE.txt'), resolve(notices, 'Wintun-LICENSE.txt'));
  }
}
const repository = process.env.GITHUB_REPOSITORY
  ? { type: 'git', url: `git+${process.env.GITHUB_SERVER_URL}/${process.env.GITHUB_REPOSITORY}.git` }
  : packageInfo.repository;
await writeFile(resolve(directory, 'package.json'), JSON.stringify({
  name,
  version: packageInfo.version,
  description: `SnapLAN native binary for ${os} ${cpu}`,
  license: packageInfo.license,
  repository,
  os: [os],
  cpu: [cpu],
  ...(os === 'linux' && { libc: ['glibc'] }),
  files: ['bin', 'licenses']
}, null, 2) + '\n');

console.log(directory);
