// Issue #177: the nodejs22.x runtime warned about callback handlers for every handler.

import { execFileSync } from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const RUNNER = path.join(__dirname, 'callback-warning', 'runner.mjs');
const SCOPE = '@opentelemetry/instrumentation-aws-lambda';
const INVOCATION_SPAN = [{ name: 'callback-warning-test', scope: SCOPE, status: 0 }];
const EXPECTED_RESULT = { orderId: 'o-1', sku: 'sku-1', reserved: 1 };

const HANDLERS = {
  async: `
    const sleep = ms => new Promise(r => setTimeout(r, ms));
    exports.handler = async ({ orderId, item }) => {
      await sleep(10);
      return { orderId, sku: item.sku, reserved: item.qty };
    };
  `,
  promise: `
    exports.handler = function (event, context) {
      return new Promise(resolve => setTimeout(() => resolve({
        orderId: event.orderId, sku: event.item.sku, reserved: event.item.qty,
      }), 10));
    };
  `,
  callback: `
    exports.handler = function (event, context, callback) {
      setTimeout(() => callback(null, {
        orderId: event.orderId, sku: event.item.sku, reserved: event.item.qty,
      }), 10);
    };
  `,
  // `length` is 0, but it uses the callback.
  restCallback: `
    const decorate = fn => (...args) => fn(...args);
    exports.handler = decorate(function (event, context, callback) {
      setTimeout(() => callback(null, {
        orderId: event.orderId, sku: event.item.sku, reserved: event.item.qty,
      }), 10);
    });
  `,
  streaming: `
    const handler = async (event, responseStream) => {
      responseStream.write(JSON.stringify({
        orderId: event.orderId, sku: event.item.sku, reserved: event.item.qty,
      }));
      responseStream.end();
    };
    handler[Symbol.for('aws.lambda.runtime.handler.streaming')] = 'response';
    exports.handler = handler;
  `,
};

type HandlerKind = keyof typeof HANDLERS;

interface FunctionShape {
  name: string;
  streaming: false | string;
  isAsync: boolean;
  argsNum: number;
  runtimeWouldWarn: boolean;
}

interface Result {
  wrapped: boolean;
  original: FunctionShape;
  handler: FunctionShape;
  result: unknown;
  error: string | null;
  spans: { name: string; scope: string; status: number }[];
}

const taskRoots: string[] = [];

afterAll(() => {
  taskRoots.forEach(taskRoot => fs.rmSync(taskRoot, { recursive: true, force: true }));
});

function invoke(kind: HandlerKind, { runtime = 'nodejs22.x', applyFix = true } = {}): Result {
  const taskRoot = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'lambda-callback-')));
  taskRoots.push(taskRoot);
  fs.writeFileSync(path.join(taskRoot, 'index.js'), HANDLERS[kind]);

  const stdout = execFileSync(
    process.execPath,
    [RUNNER, JSON.stringify({ taskRoot, runtime, applyFix })],
    { cwd: path.dirname(RUNNER), encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] }
  );
  return JSON.parse(stdout);
}

describe('handler wrapper arity on nodejs22.x', () => {
  it('reproduces the issue without the fix: an async handler gets a callback wrapper', () => {
    const result = invoke('async', { applyFix: false });

    expect(result.wrapped).toBe(true);
    expect(result.original.runtimeWouldWarn).toBe(false);
    expect(result.handler).toMatchObject({ argsNum: 3, isAsync: false, runtimeWouldWarn: true });
  });

  it.each([
    ['async', 1, true],
    ['promise', 2, false],
  ] as const)(
    'gives a %s handler a wrapper the runtime does not report as callback-based',
    (kind, originalArgs, originalIsAsync) => {
      const result = invoke(kind);

      expect(result.wrapped).toBe(true);
      expect(result.original).toMatchObject({
        argsNum: originalArgs,
        isAsync: originalIsAsync,
        runtimeWouldWarn: false,
      });
      expect(result.handler).toMatchObject({
        name: 'patchedHandlerWithoutCallback',
        argsNum: 2,
        runtimeWouldWarn: false,
      });
      expect(result.handler.runtimeWouldWarn).toBe(result.original.runtimeWouldWarn);

      expect(result.error).toBeNull();
      expect(result.result).toEqual(EXPECTED_RESULT);
      expect(result.spans).toEqual(INVOCATION_SPAN);
    }
  );

  it('keeps the callback wrapper, and the warning, for a callback handler', () => {
    const result = invoke('callback');

    expect(result.wrapped).toBe(true);
    expect(result.original).toMatchObject({ argsNum: 3, isAsync: false, runtimeWouldWarn: true });
    expect(result.handler).toMatchObject({
      name: 'patchedHandlerWithCallback',
      argsNum: 3,
      runtimeWouldWarn: true,
    });

    expect(result.error).toBeNull();
    expect(result.result).toEqual(EXPECTED_RESULT);
    expect(result.spans).toEqual(INVOCATION_SPAN);
  });

  it('still passes the callback to a handler that reads it without declaring it', () => {
    const result = invoke('restCallback');

    expect(result.original).toMatchObject({ argsNum: 0, runtimeWouldWarn: false });
    expect(result.handler).toMatchObject({
      name: 'patchedHandlerWithoutCallback',
      argsNum: 2,
      runtimeWouldWarn: false,
    });

    expect(result.error).toBeNull();
    expect(result.result).toEqual(EXPECTED_RESULT);
    expect(result.spans).toEqual(INVOCATION_SPAN);
  });

  it('leaves the streaming wrapper alone', () => {
    const result = invoke('streaming');

    expect(result.original).toMatchObject({ streaming: 'response', argsNum: 2, runtimeWouldWarn: false });
    expect(result.handler).toMatchObject({
      name: 'patchedStreamingHandler',
      streaming: 'response',
      argsNum: 3,
      runtimeWouldWarn: false,
    });

    expect(result.error).toBeNull();
    expect(result.result).toEqual(EXPECTED_RESULT);
    expect(result.spans).toEqual(INVOCATION_SPAN);
  });
});

describe('handler wrapper arity on nodejs24.x', () => {
  it('leaves upstream two-parameter wrapper as it is', () => {
    const withFix = invoke('async', { runtime: 'nodejs24.x' });
    const withoutFix = invoke('async', { runtime: 'nodejs24.x', applyFix: false });

    expect(withFix.handler).toEqual(withoutFix.handler);
    expect(withFix.handler).toMatchObject({ name: 'patchedHandler', argsNum: 2 });
    expect(withFix.result).toEqual(EXPECTED_RESULT);
    expect(withFix.spans).toEqual(INVOCATION_SPAN);
  });
});
