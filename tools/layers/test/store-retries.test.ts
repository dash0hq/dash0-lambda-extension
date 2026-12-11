// Runs the real AWS SDK against a local server, so the SDK's retry middleware runs,
// which aws-sdk-client-mock bypasses.
import assert from 'node:assert/strict';
import { createServer, type Server } from 'node:http';
import type { AddressInfo } from 'node:net';
import { after, before, beforeEach, describe, it } from 'node:test';
import { AwsLayerStore } from '../src/store.ts';

describe('AwsLayerStore retries', () => {
  let server: Server;
  let requests: string[] = [];

  before(async () => {
    server = createServer((request, response) => {
      requests.push(`${request.method} ${request.url}`);
      request.resume();
      request.on('end', () => {
        response.writeHead(500, { 'content-type': 'application/json', 'x-amzn-errortype': 'ServiceException' });
        response.end(JSON.stringify({ message: 'internal error' }));
      });
    });
    await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
    process.env.AWS_ENDPOINT_URL_LAMBDA = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
    process.env.AWS_ACCESS_KEY_ID = 'test';
    process.env.AWS_SECRET_ACCESS_KEY = 'test';
  });
  after(() => server.close());
  beforeEach(() => {
    requests = [];
  });

  it('does not retry a publish, which Lambda may have carried out', async () => {
    const store = new AwsLayerStore('eu-west-1');
    await assert.rejects(store.publish('dash0-extension-node', { zip: new Uint8Array([1]), description: 'real' }));
    assert.equal(requests.length, 1);
  });
});
