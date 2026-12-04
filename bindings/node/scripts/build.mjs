// Builds the native addon and copies it into the package as a .node file.
//
// We deliberately avoid @napi-rs/cli: a napi-rs addon is just a cdylib with the
// napi_register_module_v1 entry point, so renaming the artifact to .node is
// enough and the package keeps zero build-time JS dependencies.
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const packageDir = join(here, '..');
const workspace = join(packageDir, '..', '..');

const libName =
  process.platform === 'win32'
    ? 'irisp_embed_node.dll'
    : process.platform === 'darwin'
      ? 'libirisp_embed_node.dylib'
      : 'libirisp_embed_node.so';

const profile = process.env.IRISP_PROFILE === 'debug' ? 'debug' : 'release';
const args = ['build', '-p', 'irisp-embed-node'];
if (profile === 'release') {
  args.push('--release');
}

console.log(`[irisp] cargo ${args.join(' ')}`);
execFileSync('cargo', args, { cwd: workspace, stdio: 'inherit' });

mkdirSync(packageDir, { recursive: true });
const target = join(
  packageDir,
  `irisp_embed_node.${process.platform}-${process.arch}.node`,
);
copyFileSync(join(workspace, 'target', profile, libName), target);
console.log(`[irisp] wrote ${target}`);
