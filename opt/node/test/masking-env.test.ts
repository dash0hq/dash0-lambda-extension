/*
 * SIG-695 / SIG-699: the documented DASH0_MASK_* env vars must control masking of the
 * payload attributes the Node distro captures.
 *
 * Most hooks mask through @lumigo/node-core, which reads LUMIGO_SECRET_MASKING_REGEX*
 * only once, when it is first required. The bounded fetch response masker reads the
 * same variables. `opt/shared.sh` maps DASH0_MASK_* before the runtime starts.
 *
 * The mapping itself is tested, language-neutrally, in opt/test/shared.test.sh. This suite
 * checks the Node side: each scenario runs the real `map_masking_env` in bash, loads the
 * resulting environment into a fresh module registry, and drives the real express,
 * aws-sdk and undici hooks. The express hook covers every HTTP context (query,
 * request/response headers and bodies); undici covers the fetch response body;
 * aws-sdk covers the SQS publish and consume bodies.
 */

import { execFileSync } from 'child_process';
import * as fs from 'fs';
import * as path from 'path';
import { BasicTracerProvider, Span } from '@opentelemetry/sdk-trace-base';

const REPO_ROOT = path.resolve(__dirname, '..', '..', '..');
const SHARED_SH = path.join(REPO_ROOT, 'opt', 'shared.sh');

const MASKED = '****';

const MASKING_ENV = /^(DASH0_MASK_|LUMIGO_SECRET_MASKING_REGEX|LUMIGO_BLACKLIST_REGEX|LUMIGO_WHITELIST_KEYS_REGEXES)/;

/** Runs `map_masking_env` from opt/shared.sh and returns the masking-related result. */
const mapMaskingEnv = (input: Record<string, string>): Record<string, string> => {
  const out = execFileSync(
    'bash',
    ['-c', 'source "$1" && map_masking_env && env -0', 'bash', SHARED_SH],
    { env: { PATH: process.env.PATH, ...input }, encoding: 'utf8' }
  );
  return Object.fromEntries(
    out
      .split('\0')
      .filter(Boolean)
      .map((entry) => [entry.slice(0, entry.indexOf('=')), entry.slice(entry.indexOf('=') + 1)])
      .filter(([key]) => MASKING_ENV.test(key))
  );
};

type Captured = {
  'http.request.query': string;
  'http.request.headers': string;
  'http.request.body': string;
  'http.response.headers': string;
  'http.response.body': string;
  'fetch.response.body': string;
  'messaging.publish.body': string;
  'messaging.consume.body': string;
};
type Attribute = keyof Captured;

const HTTP_ATTRIBUTES: Attribute[] = [
  'http.request.query',
  'http.request.headers',
  'http.request.body',
  'http.response.headers',
  'http.response.body',
];
const ALL_ATTRIBUTES: Attribute[] = [
  ...HTTP_ATTRIBUTES,
  'fetch.response.body',
  'messaging.publish.body',
  'messaging.consume.body',
];

// Every context carries the same three kinds of keys: `email` (PII, not masked by default),
// `password` (masked by default), and `orderId` (never masked).
const fixtures = {
  query: { email: 'jane@example.com', password: 'q-pw', orderId: '42' },
  requestHeaders: {
    'content-type': 'application/json',
    'x-email': 'jane@example.com',
    'x-password': 'h-pw',
    authorization: 'Bearer abc',
    cookie: 'session=abc',
    'x-signature': 'sig',
    'x-orderid': '42',
  },
  requestBody: { email: 'jane@example.com', password: 'b-pw', apiToken: 't', orderId: '42' },
  responseHeaders: {
    'content-type': 'application/json',
    'x-email': 'jane@example.com',
    'x-password': 'h-pw',
    'set-cookie': 'session=abc',
    'x-orderid': '42',
  },
  responseBody: { email: 'jane@example.com', password: 'r-pw', sessionToken: 's', orderId: '42' },
  sqsPublish: {
    QueueUrl: 'https://sqs.eu-central-1.amazonaws.com/123456789012/orders',
    MessageBody: 'order 42 for jane@example.com',
    MessageAttributes: {
      email: { DataType: 'String', StringValue: 'jane@example.com' },
      password: { DataType: 'String', StringValue: 'm-pw' },
      orderId: { DataType: 'String', StringValue: '42' },
    },
  },
  sqsConsume: {
    Messages: [
      {
        MessageId: 'm1',
        Body: 'order 42 for jane@example.com',
        MessageAttributes: {
          email: { DataType: 'String', StringValue: 'jane@example.com' },
          password: { DataType: 'String', StringValue: 'm-pw' },
          orderId: { DataType: 'String', StringValue: '42' },
        },
      },
    ],
  },
};

const span = (attributes: Record<string, string> = {}): Span =>
  new BasicTracerProvider().getTracer('masking').startSpan('s', { attributes }) as Span;

/**
 * Applies the mapped environment, loads the distro in a fresh module registry so
 * node-core builds its scrubbers from that environment, and captures every attribute.
 */
const captureWith = (input: Record<string, string>, f: typeof fixtures = fixtures): Captured =>
  captureWithEnv(mapMaskingEnv(input), f);

/** Like `captureWith`, but with exactly the given masking environment, without `map_masking_env`. */
const captureWithEnv = (mapped: Record<string, string>, f: typeof fixtures = fixtures): Captured => {
  const saved = { ...process.env };
  for (const key of Object.keys(process.env)) if (MASKING_ENV.test(key)) delete process.env[key];
  Object.assign(process.env, mapped);

  try {
    let captured!: Captured;
    jest.isolateModules(() => {
      const { ExpressHooks } = require('../distro/src/instrumentations/express/express');
      const { preRequestHook, responseHook } = require('../distro/src/instrumentations/aws-sdk/hooks');

      const httpSpan = span();
      const res: any = {
        end: () => undefined,
        send: () => undefined,
        getHeaders: () => f.responseHeaders,
      };
      ExpressHooks.requestHook(httpSpan, {
        req: { query: f.query, headers: f.requestHeaders, body: f.requestBody },
        res,
      });
      res.send(JSON.stringify(f.responseBody));
      res.end();

      const sqsAttributes = { 'rpc.service': 'SQS', 'messaging.destination.name': 'orders' };
      const publishSpan = span({ ...sqsAttributes, 'rpc.method': 'SendMessage' });
      preRequestHook(publishSpan, { request: { commandInput: f.sqsPublish } });
      const consumeSpan = span({ ...sqsAttributes, 'rpc.method': 'ReceiveMessage' });
      responseHook(consumeSpan, {
        response: { request: { commandInput: {} }, requestId: 'r', data: f.sqsConsume },
        moduleVersion: 'x',
      });

      const Undici = require('../distro/src/instrumentations/undici/UndiciInstrumentation').default;
      const undici = new Undici().getInstrumentation();
      const fetchSpan = span();
      // Undici 8 (Node 26) renamed the Request callbacks; fake the ones the running Node uses.
      const [onData, onComplete, onError] = process.versions.undici?.startsWith('8.')
        ? ['onResponseData', 'onResponseEnd', 'onResponseError']
        : ['onData', 'onComplete', 'onError'];
      const request = Object.create({ [onData]() {}, [onComplete]() {}, [onError]() {} });
      try {
        undici.getConfig().responseHook(fetchSpan, {
          request,
          response: { headers: [Buffer.from('content-type'), Buffer.from('application/graphql-response+json')] },
        });
        request[onData](Buffer.from(JSON.stringify(f.responseBody)));
        request[onComplete]();
      } finally {
        undici.disable();
      }

      captured = {
        ...(Object.fromEntries(HTTP_ATTRIBUTES.map((a) => [a, httpSpan.attributes[a]])) as any),
        'fetch.response.body': fetchSpan.attributes['http.response.body'],
        'messaging.publish.body': publishSpan.attributes['messaging.publish.body'],
        'messaging.consume.body': consumeSpan.attributes['messaging.consume.body'],
      };
    });
    return captured;
  } finally {
    process.env = saved;
  }
};

/** Values of every key in the captured JSON whose name ends with `suffix` (case-insensitive). */
const valuesOf = (json: string, suffix: string): unknown[] => {
  const found: unknown[] = [];
  const walk = (node: unknown) => {
    if (Array.isArray(node)) node.forEach(walk);
    else if (node && typeof node === 'object')
      for (const [key, value] of Object.entries(node)) {
        if (key.toLowerCase().endsWith(suffix.toLowerCase())) found.push(value);
        else walk(value);
      }
  };
  walk(JSON.parse(json));
  return found;
};

const expectMasked = (captured: Captured, attributes: Attribute[], key: string) => {
  for (const attribute of attributes) {
    const values = valuesOf(captured[attribute], key);
    expect({ attribute, key, values }).toEqual({
      attribute,
      key,
      values: expect.arrayContaining([MASKED]),
    });
    expect({ attribute, key, values }).toEqual({ attribute, key, values: values.map(() => MASKED) });
  }
};

const expectClear = (captured: Captured, attributes: Attribute[], key: string) => {
  for (const attribute of attributes) {
    const values = valuesOf(captured[attribute], key);
    expect({ attribute, key, hasValues: values.length > 0 }).toEqual({ attribute, key, hasValues: true });
    expect({ attribute, key, masked: values.includes(MASKED) }).toEqual({ attribute, key, masked: false });
  }
};

const except = (...excluded: Attribute[]) => ALL_ATTRIBUTES.filter((a) => !excluded.includes(a));

const DEFAULT_RULES = [
  '.*pass.*',
  '.*key.*',
  '.*secret.*',
  '.*credential.*',
  '.*passphrase.*',
  '.*token.*',
  '.*signature.*',
  '.*authorization.*',
  '.*cookie.*',
];

describe('DASH0_MASK_* env vars → Node distro masking', () => {
  describe('defaults (nothing configured)', () => {
    let captured: Captured;
    beforeAll(() => {
      captured = captureWith({});
    });

    test('mask passwords in every captured attribute', () => {
      expectMasked(captured, ALL_ATTRIBUTES, 'password');
    });

    test('mask tokens, authorization and signature headers', () => {
      expectMasked(captured, ['http.request.body'], 'apiToken');
      expectMasked(captured, ['http.response.body'], 'sessionToken');
      expectMasked(captured, ['http.request.headers'], 'authorization');
      expectMasked(captured, ['http.request.headers'], 'x-signature');
    });

    test('mask cookie and set-cookie headers', () => {
      expectMasked(captured, ['http.request.headers'], 'cookie');
      expectMasked(captured, ['http.response.headers'], 'set-cookie');
    });

    test('mask the same keys in the fetch response body when no masking variable is set at all', () => {
      // Without map_masking_env no LUMIGO_* variable is set, so the fetch masker uses its own
      // copy of the defaults (opt/test/shared.test.sh checks that copy against the others).
      const unmapped = captureWithEnv({}, { ...fixtures, responseBody: { password: 'r-pw', sessionCookie: 'session=abc', orderId: '42' } } as any);
      expectMasked(unmapped, ['fetch.response.body'], 'password');
      expectMasked(unmapped, ['fetch.response.body'], 'sessionCookie');
      expectClear(unmapped, ['fetch.response.body'], 'orderId');
    });

    test('leave email and orderId in clear text', () => {
      expectClear(captured, ALL_ATTRIBUTES, 'email');
      expectClear(captured, ALL_ATTRIBUTES, 'orderId');
    });
  });

  describe('DASH0_MASK_RULES', () => {
    let captured: Captured;
    beforeAll(() => {
      captured = captureWith({ DASH0_MASK_RULES: '[".*email.*"]' });
    });

    test('masks matching keys in every captured attribute', () => {
      expectMasked(captured, ALL_ATTRIBUTES, 'email');
    });

    test('replaces the default rules, like it does in the Rust extension', () => {
      expectClear(captured, ALL_ATTRIBUTES, 'password');
    });

    test('can extend the defaults by listing them', () => {
      const extended = captureWith({ DASH0_MASK_RULES: JSON.stringify([...DEFAULT_RULES, '.*email.*']) });
      expectMasked(extended, ALL_ATTRIBUTES, 'email');
      expectMasked(extended, ALL_ATTRIBUTES, 'password');
      expectClear(extended, ALL_ATTRIBUTES, 'orderId');
    });

    test('masks the whole SQS message body when it names MessageBody', () => {
      const body = captureWith({ DASH0_MASK_RULES: '[".*MessageBody.*"]' })['messaging.publish.body'];
      expect(JSON.parse(body).MessageBody).toBe(MASKED);
    });

    test('falls back to the defaults when it is not valid JSON', () => {
      expectMasked(captureWith({ DASH0_MASK_RULES: 'not json' }), ALL_ATTRIBUTES, 'password');
    });

    test('still applies to a payload whose per-payload var is invalid', () => {
      const captured = captureWith({ DASH0_MASK_RULES: '[".*email.*"]', DASH0_MASK_REQUEST_BODY: 'nope' });
      expectMasked(captured, ['http.request.body', 'messaging.publish.body'], 'email');
    });
  });

  describe.each<[string, Attribute[]]>([
    ['DASH0_MASK_REQUEST_BODY', ['http.request.body', 'messaging.publish.body']],
    ['DASH0_MASK_RESPONSE_BODY', ['http.response.body', 'fetch.response.body', 'messaging.consume.body']],
    ['DASH0_MASK_REQUEST_HEADERS', ['http.request.headers']],
    ['DASH0_MASK_RESPONSE_HEADERS', ['http.response.headers']],
    ['DASH0_MASK_QUERY_PARAMS', ['http.request.query']],
  ])('%s', (envVar, scoped) => {
    test(`masks matching keys in ${scoped.join(', ')} only`, () => {
      const captured = captureWith({ [envVar]: '[".*email.*"]' });
      expectMasked(captured, scoped, 'email');
      expectClear(captured, except(...scoped), 'email');
    });

    test('keeps the defaults for every other attribute', () => {
      const captured = captureWith({ [envVar]: '[".*email.*"]' });
      expectMasked(captured, except(...scoped), 'password');
    });

    test('takes precedence over DASH0_MASK_RULES for its own attributes', () => {
      const captured = captureWith({ DASH0_MASK_RULES: '[".*orderId.*"]', [envVar]: '[".*email.*"]' });
      expectMasked(captured, scoped, 'email');
      expectClear(captured, scoped, 'orderId');
      expectMasked(captured, except(...scoped), 'orderId');
    });
  });

  describe('the value "all"', () => {
    test('DASH0_MASK_REQUEST_BODY=all replaces request and SQS publish bodies with ****', () => {
      const captured = captureWith({ DASH0_MASK_REQUEST_BODY: 'all' });
      expect(captured['http.request.body']).toBe(JSON.stringify(MASKED));
      expect(captured['messaging.publish.body']).toBe(JSON.stringify(MASKED));
      expectClear(captured, ['http.response.body', 'messaging.consume.body'], 'email');
    });

    test('DASH0_MASK_RESPONSE_BODY=all replaces response and SQS consume bodies with ****', () => {
      const captured = captureWith({ DASH0_MASK_RESPONSE_BODY: 'all' });
      expect(captured['http.response.body']).toBe(JSON.stringify(MASKED));
      expect(captured['fetch.response.body']).toBe(JSON.stringify(MASKED));
      expect(captured['messaging.consume.body']).toBe(JSON.stringify(MASKED));
    });
  });

  test.each([
    {
      name: 'general regex alternative', input: { DASH0_MASK_RULES: '["email|password"]' },
      body: { email: 'hidden', password: 'hidden', orderId: 42 },
      legacy: '{"email":"****","password":"****","orderId":42}', fetch: undefined,
    },
    {
      name: 'invalid effective legacy config', input: { LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES: '[' },
      body: { password: 'hidden' }, legacy: '{"password":"****"}', fetch: undefined,
    },
    {
      name: 'legacy allow-list', input: { LUMIGO_WHITELIST_KEYS_REGEXES: '["password"]' },
      body: { password: 'configured-clear' }, legacy: '{"password":"configured-clear"}', fetch: undefined,
    },
    {
      name: 'all before size reduction', input: { DASH0_MASK_RESPONSE_BODY: 'all' },
      body: { password: 'x'.repeat(5000) }, legacy: '"****"', fetch: undefined,
    },
    {
      name: 'UTF-8 bytes versus characters', input: {}, body: { note: 'é'.repeat(2500) },
      legacy: JSON.stringify({ note: 'é'.repeat(2500) }), fetch: undefined,
    },
    {
      name: 'matched null', input: {}, body: { password: null },
      legacy: '{"password":null}', fetch: '{"password":"****"}',
    },
    {
      name: 'all with null', input: { DASH0_MASK_RESPONSE_BODY: 'all' },
      body: null, legacy: 'null', fetch: '"****"',
    },
  ])('documents the fetch/legacy masking difference: $name', ({ input, body, legacy, fetch }) => {
    const captured = captureWith(input, { ...fixtures, responseBody: body } as any);
    expect(captured['http.response.body']).toBe(legacy);
    expect(captured['fetch.response.body']).toBe(fetch);
  });

  describe('DASH0_MASK_IN_EXTENSION=true (the extension masks instead)', () => {
    test('masks nothing in the distro with the default rules', () => {
      const captured = captureWith({ DASH0_MASK_IN_EXTENSION: 'true' });
      expectClear(captured, ALL_ATTRIBUTES, 'password');
      expectClear(captured, ['http.request.body'], 'apiToken');
      expectClear(captured, ['http.request.headers'], 'authorization');
    });

    test('ignores DASH0_MASK_* and LUMIGO_* rules, which only the extension applies', () => {
      const captured = captureWith({
        DASH0_MASK_IN_EXTENSION: 'true',
        DASH0_MASK_RULES: '[".*email.*"]',
        DASH0_MASK_REQUEST_BODY: 'all',
        LUMIGO_SECRET_MASKING_REGEX_HTTP_RESPONSE_BODIES: '[".*email.*"]',
      });
      expectClear(captured, ALL_ATTRIBUTES, 'email');
      expectClear(captured, ALL_ATTRIBUTES, 'password');
    });

    // tests/masking_e2e.rs sends these exact captures through the extension and checks it masks
    // them. Regenerate with UPDATE_FIXTURES=1 when the distro's capture changes.
    test('captures what tests/testdata/distro_captured_node.json holds', () => {
      const secret = 'XQZ-E2E-SECRET';
      // A JSON message body is a string to both maskers, so the secret goes in an attribute.
      const message = 'order 42 for jane';
      const attributes = {
        email: { DataType: 'String', StringValue: 'jane' },
        password: { DataType: 'String', StringValue: secret },
      };
      const captured = captureWith(
        { DASH0_MASK_IN_EXTENSION: 'true' },
        {
          query: { email: 'jane', password: secret, orderId: '42' },
          requestHeaders: { 'content-type': 'application/json', 'x-email': 'jane', authorization: `Bearer ${secret}` },
          requestBody: { email: 'jane', apiToken: secret, orderId: 42 },
          responseHeaders: { 'content-type': 'application/json', 'x-email': 'jane', 'x-api-key': secret },
          responseBody: { email: 'jane', sessionToken: secret },
          sqsPublish: { QueueUrl: 'https://sqs.eu-west-1.amazonaws.com/123456789012/orders', MessageBody: message, MessageAttributes: attributes },
          sqsConsume: { Messages: [{ MessageId: 'm1', Body: message, MessageAttributes: attributes }] },
        } as any
      );
      const file = path.join(REPO_ROOT, 'tests', 'testdata', 'distro_captured_node.json');
      if (process.env.UPDATE_FIXTURES) fs.writeFileSync(file, JSON.stringify(captured, null, 2) + '\n');
      expect(captured).toEqual(JSON.parse(fs.readFileSync(file, 'utf8')));
      for (const value of Object.values(captured)) expect(value).toContain(secret);
    });

    test('still cuts bodies to the attribute limit as valid JSON', () => {
      const saved = { ...process.env };
      Object.assign(process.env, mapMaskingEnv({ DASH0_MASK_IN_EXTENSION: 'true' }));
      try {
        jest.isolateModules(() => {
          const { scrubHttpPayload } = require('../distro/src/tools/payloads');
          const { ScrubContext } = require('@lumigo/node-core');
          const body = { password: 'b-pw', items: Array.from({ length: 200 }, (_, i) => ({ id: i })) };
          const cut = scrubHttpPayload(body, 'application/json', ScrubContext.HTTP_REQUEST_BODY, 200);
          expect(cut.length).toBeLessThan(JSON.stringify(body).length);
          expect(JSON.parse(cut).password).toBe('b-pw');
        });
      } finally {
        process.env = saved;
      }
    });
  });

  describe('legacy LUMIGO_* variables', () => {
    test('still work on their own', () => {
      const captured = captureWith({
        LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES: '[".*email.*"]',
      });
      expectMasked(captured, ['http.request.body', 'messaging.publish.body'], 'email');
    });

    test('LUMIGO_BLACKLIST_REGEX still works on its own', () => {
      expectMasked(captureWith({ LUMIGO_BLACKLIST_REGEX: '[".*email.*"]' }), ALL_ATTRIBUTES, 'email');
    });

    test('are overridden by the DASH0_MASK_* equivalent', () => {
      const captured = captureWith({
        LUMIGO_SECRET_MASKING_REGEX: '[".*orderId.*"]',
        DASH0_MASK_RULES: '[".*email.*"]',
        LUMIGO_SECRET_MASKING_REGEX_HTTP_REQUEST_BODIES: '[".*orderId.*"]',
        DASH0_MASK_REQUEST_BODY: '[".*email.*"]',
      });
      expectMasked(captured, ALL_ATTRIBUTES, 'email');
      expectClear(captured, ALL_ATTRIBUTES, 'orderId');
    });
  });
});
