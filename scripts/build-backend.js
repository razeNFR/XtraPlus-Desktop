'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const rootDir = path.resolve(__dirname, '..');
const homeDir = os.homedir();
const cargoHome = process.env.CARGO_HOME || path.join(homeDir, '.cargo');
const rustupHome = process.env.RUSTUP_HOME || path.join(homeDir, '.rustup');

function pushDriveVariants(list, dir, alias) {
  if (!dir) return;
  const resolved = path.resolve(dir);
  const seen = new Set();
  const variants = [resolved];
  // On Windows, rustc/cargo may emit either uppercase or lowercase drive letters
  if (/^[a-zA-Z]:\\/.test(resolved)) {
    variants.push(resolved[0].toLowerCase() + resolved.slice(1));
    variants.push(resolved[0].toUpperCase() + resolved.slice(1));
    variants.push(resolved.replace(/\\/g, '/'));
  }
  for (const v of variants) {
    if (!seen.has(v)) {
      seen.add(v);
      list.push(`--remap-path-prefix=${v}=${alias}`);
    }
  }
}

const flags = [];
// Most specific prefixes first so cargo/rustup remap cleanly before homeDir
const registrySrc = path.join(cargoHome, 'registry', 'src');
if (fs.existsSync(registrySrc)) {
  try {
    for (const entry of fs.readdirSync(registrySrc)) {
      pushDriveVariants(flags, path.join(registrySrc, entry), '/cargo/registry');
    }
  } catch (_) {}
}
pushDriveVariants(flags, path.join(cargoHome, 'registry', 'src'), '/cargo/registry');
pushDriveVariants(flags, path.join(cargoHome, 'git', 'checkouts'), '/cargo/git');
pushDriveVariants(flags, cargoHome, '/cargo');
pushDriveVariants(flags, rustupHome, '/rustup');
pushDriveVariants(flags, rootDir, '/src');
pushDriveVariants(flags, homeDir, '/home');

const env = { ...process.env };
// Combine with any pre-existing CARGO_ENCODED_RUSTFLAGS / RUSTFLAGS if set
const existing = env.CARGO_ENCODED_RUSTFLAGS
  ? env.CARGO_ENCODED_RUSTFLAGS.split('\x1f').filter(Boolean)
  : env.RUSTFLAGS
    ? env.RUSTFLAGS.split(/\s+/).filter(Boolean)
    : [];
delete env.RUSTFLAGS;
env.CARGO_ENCODED_RUSTFLAGS = [...existing, ...flags].join('\x1f');

const extraArgs = process.argv.slice(2);
const cargoArgs = ['build', '--release', '-p', 'xtra-backend', ...extraArgs];
const res = spawnSync('cargo', cargoArgs, {
  cwd: rootDir,
  env,
  stdio: 'inherit',
  shell: false,
});

if (res.error) {
  console.error('[build-backend] Failed to run cargo:', res.error.message);
  process.exit(1);
}
process.exit(res.status ?? 0);
