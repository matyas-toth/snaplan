#!/usr/bin/env node
const { spawn } = require('node:child_process');
const path = require('node:path');
const os = require('node:os');
const platforms = require('./platforms.json');

function run() {
  const { platform, arch } = process;
  const variant = `${platform}-${arch}`;
  if (!Object.values(platforms).some(parts => parts.join('-') === variant)) {
    throw new Error(`no native binary for ${variant}; see DEVELOPMENT.md for source builds`);
  }
  const name = `snaplan-${variant}`;
  let manifest;
  try {
    manifest = require.resolve(`${name}/package.json`);
  } catch {
    if (platform === 'linux' && !process.report.getReport().header.glibcVersionRuntime) {
      throw new Error('npm binaries for Linux require glibc; see DEVELOPMENT.md for source builds');
    }
    throw new Error(`native package ${name} is missing; reinstall with npm install -g snaplan --include=optional`);
  }
  const binary = path.join(path.dirname(manifest), 'bin', platform === 'win32' ? 'snaplan.exe' : 'snaplan');
  const child = spawn(binary, process.argv.slice(2), { stdio: 'inherit' });
  const forwardInterrupt = () => child.kill('SIGINT');
  const forwardTerminate = () => child.kill('SIGTERM');
  process.on('SIGINT', forwardInterrupt);
  process.on('SIGTERM', forwardTerminate);
  child.on('error', error => {
    console.error(`snaplan: ${error.message}`);
    process.exitCode = 1;
  });
  child.on('close', (code, signal) => {
    process.off('SIGINT', forwardInterrupt);
    process.off('SIGTERM', forwardTerminate);
    process.exitCode = code ?? (128 + (os.constants.signals[signal] ?? 0));
  });
}

try {
  run();
} catch (error) {
  console.error(`snaplan: ${error.message}`);
  process.exitCode = 1;
}
