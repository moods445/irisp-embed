// Stage the npm packages that get published from CI.
//
//   node scripts/stage-npm.mjs --binaries <dir> --out <dir>
//
// Each platform binary (`irisp_embed_node.<platform>-<arch>.node`) becomes a
// small `@irisp/embed-<platform>-<arch>` package declared as an optional
// dependency of the main `@irisp/embed` loader. npm installs only the package
// matching the consumer's os/cpu, so the main package ships no native binary.

import { copyFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const packageDir = resolve(dirname(fileURLToPath(import.meta.url)), '..');

const args = new Map();
for (let i = 2; i < process.argv.length; i += 2) {
  const flag = process.argv[i];
  if (!flag.startsWith('--')) throw new Error(`unexpected argument: ${flag}`);
  args.set(flag.slice(2), process.argv[i + 1]);
}

const binaries = resolve(args.get('binaries') ?? join(packageDir, '..', '..', 'dist', 'release', 'node'));
const out = resolve(args.get('out') ?? join(packageDir, '..', '..', 'dist', 'npm'));
const manifest = JSON.parse(readFileSync(join(packageDir, 'package.json'), 'utf8'));

const platforms = [
  ['linux-x64', 'linux', 'x64'],
  ['linux-arm64', 'linux', 'arm64'],
  ['darwin-x64', 'darwin', 'x64'],
  ['darwin-arm64', 'darwin', 'arm64'],
  ['win32-x64', 'win32', 'x64'],
];

const missing = platforms
  .map(([key]) => join(binaries, `irisp_embed_node.${key}.node`))
  .filter((path) => !existsSync(path));
if (missing.length > 0) {
  throw new Error(`missing platform binaries:\n${missing.join('\n')}`);
}

for (const [name, version] of Object.entries(manifest.optionalDependencies ?? {})) {
  if (version !== manifest.version) {
    throw new Error(`${name} is pinned to ${version}, expected ${manifest.version}; bump package.json first`);
  }
}

const repository = manifest.repository ?? {
  type: 'git',
  url: 'git+https://github.com/moods445/irisp-embed.git',
};

const platformsDir = join(out, 'platforms');
const mainDir = join(out, 'main');
mkdirSync(platformsDir, { recursive: true });
mkdirSync(mainDir, { recursive: true });

for (const [key, os, cpu] of platforms) {
  const dir = join(platformsDir, key);
  const file = `irisp_embed_node.${key}.node`;
  mkdirSync(dir, { recursive: true });
  copyFileSync(join(binaries, file), join(dir, file));
  writeFileSync(
    join(dir, 'package.json'),
    `${JSON.stringify(
      {
        name: `${manifest.name}-${key}`,
        version: manifest.version,
        description: `${manifest.description} (${key})`,
        license: manifest.license,
        repository,
        os: [os],
        cpu: [cpu],
        main: file,
        files: [file],
      },
      null,
      2,
    )}\n`,
  );
}

for (const file of ['index.js', 'index.d.ts', 'package.json']) {
  copyFileSync(join(packageDir, file), join(mainDir, file));
}

console.log(`staged npm packages for ${manifest.name}@${manifest.version} in ${out}`);
