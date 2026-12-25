import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const launcher = fileURLToPath(new URL('../npm/bin/dwave.cjs', import.meta.url));
const hostTarget = `${process.platform}-${process.arch}`;

// Preloaded into the launcher: logs every child it starts, then really starts it.
const recordChildren = `
const childProcess = require('node:child_process');
const { appendFileSync } = require('node:fs');
for (const name of ['exec', 'execFile', 'execFileSync', 'execSync', 'fork', 'spawn', 'spawnSync']) {
  const original = childProcess[name];
  childProcess[name] = (...args) => {
    appendFileSync(process.env.CHILD_LOG, JSON.stringify(args[0]) + '\\n');
    return original(...args);
  };
}
`;

// Copies the real launcher next to a synthetic target map, away from the checkout.
function fixture(t, targets) {
  const root = mkdtempSync(join(tmpdir(), 'dwave launcher '));
  t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 }));
  const bin = join(root, 'bin', 'dwave.cjs');
  const preload = join(root, 'record-children.cjs');
  const childLog = join(root, 'children.log');
  mkdirSync(dirname(bin));
  copyFileSync(launcher, bin);
  writeFileSync(join(root, 'targets.json'), JSON.stringify(targets));
  writeFileSync(preload, recordChildren);

  return {
    root,
    run: (...args) => spawnSync(process.execPath, ['--require', preload, bin, ...args], {
      encoding: 'utf8',
      env: { ...process.env, CHILD_LOG: childLog },
    }),
    children: () => existsSync(childLog)
      ? readFileSync(childLog, 'utf8').trim().split('\n').map(line => JSON.parse(line))
      : [],
  };
}

test('launcher reports an unsupported target without starting a child', t => {
  const { run, children } = fixture(t, { 'synthetic-one': 'dwave', 'synthetic-two': 'dwave.exe' });
  const result = run('--version');

  assert.equal(result.status, 1);
  assert.equal(result.stdout, '');
  for (const target of [hostTarget, 'synthetic-one', 'synthetic-two']) {
    assert.ok(result.stderr.includes(target), `stderr should name ${target}: ${result.stderr}`);
  }
  assert.deepEqual(children(), []);
});

test('launcher reports a missing executable for a supported target', t => {
  const { root, run, children } = fixture(t, { [hostTarget]: 'missing.exe' });
  const result = run('--version');

  assert.equal(result.status, 1);
  assert.equal(result.stdout, '');
  assert.ok(result.stderr.includes(`could not start its ${hostTarget} binary: `), result.stderr);
  assert.deepEqual(children(), [join(root, 'native', hostTarget, 'missing.exe')]);
});

test('launcher preserves argument boundaries and propagates exit codes 0 and 10', t => {
  const { root, run, children } = fixture(t, { [hostTarget]: 'native.exe' });
  // A copy of Node stands in for the native binary; its first argument is the
  // script that reports what it received.
  const native = join(root, 'native', hostTarget, 'native.exe');
  mkdirSync(dirname(native), { recursive: true });
  copyFileSync(process.execPath, native);
  const report = join(root, 'report arguments.cjs');
  writeFileSync(report, `
    process.stdout.write(JSON.stringify(process.argv.slice(3)));
    process.exitCode = Number(process.argv[2]);
  `);

  const args = ['watch', 'add', 'owner/repo#123', '--note', 'two  spaced words', '#', '', 'a "quoted" word'];
  for (const status of [0, 10]) {
    const result = run(report, String(status), ...args);
    assert.equal(result.status, status, result.stderr);
    assert.deepEqual(JSON.parse(result.stdout), args);
    assert.equal(result.stderr, '');
  }
  assert.deepEqual(children(), [native, native]);
});
