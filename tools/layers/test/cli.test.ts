// Runs layers.ts as the Makefile and the workflows do. Each case fails on its
// arguments, before the tool calls AWS.
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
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

/**
 * Runs `publish` against a local Lambda that has no such layer and fails the
 * publish, and returns the region the publish request was signed for.
 */
async function signedPublishRegion(args: string[], env: NodeJS.ProcessEnv): Promise<string | undefined> {
  let region: string | undefined;
  const server = createServer((request, response) => {
    request.resume();
    if (request.method === 'GET') {
      response.writeHead(404, { 'x-amzn-errortype': 'ResourceNotFoundException' }).end('{}');
      return;
    }
    region = /Credential=[^/]+\/[^/]+\/([^/]+)\//.exec(request.headers.authorization ?? '')?.[1];
    response.writeHead(400, { 'x-amzn-errortype': 'InvalidParameterValueException' }).end('{}');
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const zip = join(mkdtempSync(join(tmpdir(), 'layer-')), 'layer.zip');
  writeFileSync(zip, 'zip');
  const child = spawn(process.execPath, [TOOL, 'publish', 'node', 'layer', zip, '--description', 'd', ...args], {
    env: {
      PATH: process.env.PATH,
      HOME: mkdtempSync(join(tmpdir(), 'home-')), // no AWS profile
      AWS_ACCESS_KEY_ID: 'test',
      AWS_SECRET_ACCESS_KEY: 'test',
      AWS_ENDPOINT_URL: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
      ...env,
    },
    stdio: 'ignore',
  });
  await new Promise((resolve) => child.on('exit', resolve));
  server.close();
  return region;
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

  it('publishes to the --region it is given', async () => {
    assert.equal(await signedPublishRegion(['--region', 'eu-west-1'], { AWS_REGION: 'us-east-1' }), 'eu-west-1');
  });

  it('publishes to AWS_DEFAULT_REGION for an empty --region and no AWS_REGION', async () => {
    assert.equal(await signedPublishRegion(['--region', ''], { AWS_DEFAULT_REGION: 'eu-central-1' }), 'eu-central-1');
  });

  it('refuses to verify an empty regions file instead of passing', () => {
    const regions = join(mkdtempSync(join(tmpdir(), 'regions-')), 'regions.txt');
    writeFileSync(regions, '\n');
    const { status, stderr } = run('verify', '36', '--regions-file', regions);
    assert.equal(status, 1);
    assert.match(stderr, /^error: .*regions\.txt lists no regions/);
  });

  it('refuses an empty --description, which would match any version without one', () => {
    const { status, stderr } = run('publish', 'node', 'layer', 'missing.zip', '--description', '');
    assert.equal(status, 1);
    assert.match(stderr, /^error: usage: publish /);
  });
});
