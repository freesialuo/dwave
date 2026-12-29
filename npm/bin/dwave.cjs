#!/usr/bin/env node

const { spawn } = require('node:child_process');
const { constants } = require('node:os');
const { join } = require('node:path');
const targets = require('../targets.json');

const target = `${process.platform}-${process.arch}`;
const executable = targets[target];

if (!executable) {
  console.error(`dwave has no bundled binary for ${target}. Supported targets: ${Object.keys(targets).join(', ')}.`);
  process.exitCode = 1;
} else {
  const binary = join(__dirname, '..', 'native', target, executable);
  const child = spawn(binary, process.argv.slice(2), { stdio: 'inherit' });

  // Supervisors may signal just the launcher's PID instead of the process group.
  const handlers = new Map();
  if (process.platform !== 'win32') {
    for (const signal of ['SIGTERM', 'SIGINT', 'SIGHUP', 'SIGQUIT']) {
      const forward = () => child.kill(signal);
      handlers.set(signal, forward);
      process.on(signal, forward);
    }
  }

  child.on('error', (error) => {
    console.error(`dwave could not start its ${target} binary: ${error.message}`);
    process.exitCode = 1;
  });
  child.on('close', (code, signal) => {
    for (const [name, handler] of handlers) process.off(name, handler);
    process.exitCode ??= signal ? 128 + constants.signals[signal] : (code ?? 1);
  });
}
