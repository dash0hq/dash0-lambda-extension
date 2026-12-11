// Runs layers.ts as the Makefile and the workflows do. Each case fails on its
// arguments, before the tool calls AWS.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { join } from 'node:path';
import { describe, it } from 'node:test';

const TOOL = join(import.meta.dirname, '../src/layers.ts');

function run(...args: string[]) {
  const { status, stdout, stderr } = spawnSync(process.execPath, [TOOL, ...args], {
    encoding: 'utf8',
    // Unroutable credentials, in case a case reaches AWS by mistake.
    env: { ...process.env, AWS_ACCESS_KEY_ID: 'test', AWS_SECRET_ACCESS_KEY: 'test', AWS_ENDPOINT_URL: 'http://127.0.0.1:9' },
  });
  return { status, stdout, stderr };
}

describe('layers.ts', () => {
  it('reports an option without its value as a usage error, without a stack trace', () => {
    const { status, stderr } = run('publish', 'node', 'layer', 'missing.zip', '--description', 'd', '--version');
    assert.equal(status, 1);
    assert.match(stderr, /^error: Option '--version <value>' argument missing/);
    assert.doesNotMatch(stderr, /at .*\.ts:\d+/);
  });

  it('treats an empty --version as auto', () => {
    // It gets past the version and fails on reading the zip.
    const { status, stderr } = run('publish', 'node', 'layer', 'missing.zip', '--description', 'd', '--version', '');
    assert.notEqual(status, 0);
    assert.doesNotMatch(stderr, /version must be/);
    assert.match(stderr, /ENOENT.*missing\.zip/);
  });

  it('rejects a version that is not a number or auto', () => {
    const { status, stderr } = run('publish', 'node', 'layer', 'missing.zip', '--description', 'd', '--version', 'v3');
    assert.equal(status, 1);
    assert.match(stderr, /^error: version must be a positive number or 'auto', got 'v3'/);
  });
});
