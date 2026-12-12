/*
 * Handler for the `named-https-import-*` functions.
 *
 * It is an ES module that imports `request` *by name*, the way `aws-jwt-verify` does, where
 * the other Node fixtures write `import https from 'https'` or `require('https')`. On
 * nodejs26.x the layer once left named imports of `http` and `https` pointing at the
 * original, uninstrumented functions: the request still worked, but it produced no client
 * span and carried no `traceparent`. See `tests/src/test-node-named-https-import.test.ts`.
 *
 * Keep it a `.mjs` file with no `package.json` beside it; a CommonJS handler cannot use
 * `import`.
 */
import { request } from 'https';

export async function handler(event) {
  console.log('Handler invoked with event:', event);

  const postData = JSON.stringify({ title: 'foo', body: 'bar', userId: 1 });

  const response = await new Promise((resolve, reject) => {
    const req = request('https://jsonplaceholder.typicode.com/posts', {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        'Content-Length': Buffer.byteLength(postData),
      },
    }, (res) => {
      res.resume();
      res.on('end', () => resolve({ statusCode: res.statusCode }));
    });
    req.on('error', reject);
    req.write(postData);
    req.end();
  });

  console.log(`response.statusCode: ${response.statusCode}`);

  return {
    statusCode: 200,
    body: JSON.stringify({ message: 'Success' }),
  };
}
