/*
 * Runner for `callback-warning.test.ts`, in its own process like `handler-resolution/`.
 * `runtimeMetadata`, `runtimeWouldWarn` and the invoke functions copy
 * /var/runtime/index.mjs of public.ecr.aws/lambda/nodejs:22 (release 22.23.5).
 */

import path from 'path';
import { createRequire } from 'module';
import { Writable } from 'stream';

const require = createRequire(import.meta.url);
const scenario = JSON.parse(process.argv[2]);

process.env.LAMBDA_TASK_ROOT = scenario.taskRoot;
process.env._HANDLER = 'index.handler';
process.env.AWS_EXECUTION_ENV = `AWS_Lambda_${scenario.runtime}`;
process.env.AWS_LAMBDA_FUNCTION_NAME = 'callback-warning-test';
delete process.env.AWS_LAMBDA_NODEJS_DISABLE_CALLBACK_WARNING;

const { AwsLambdaInstrumentation } = require('@opentelemetry/instrumentation-aws-lambda');
const { registerInstrumentations } = require('@opentelemetry/instrumentation');
const { NodeTracerProvider } = require('@opentelemetry/sdk-trace-node');
const { InMemorySpanExporter, SimpleSpanProcessor } = require('@opentelemetry/sdk-trace-base');

// Built by `npm run build`, like the distro modules `handler-resolution/` loads.
const { chooseHandlerWrapperByArity } = require('../../distro/dist/src/lambdaHandlerArity.js');

const HANDLER_STREAMING = Symbol.for('aws.lambda.runtime.handler.streaming');

function runtimeMetadata(handlerFunc) {
  let isAsync;
  try {
    isAsync = Boolean(
      handlerFunc &&
        typeof handlerFunc === 'function' &&
        handlerFunc.constructor &&
        handlerFunc.constructor.name === 'AsyncFunction'
    );
  } catch {
    isAsync = false;
  }
  return {
    streaming: handlerFunc[HANDLER_STREAMING] ? handlerFunc[HANDLER_STREAMING] : false,
    isAsync,
    argsNum: handlerFunc.length,
  };
}

function runtimeWouldWarn(metadata) {
  return (
    process.env.AWS_LAMBDA_NODEJS_DISABLE_CALLBACK_WARNING === undefined &&
    metadata !== undefined &&
    metadata.argsNum == 3 &&
    metadata.isAsync == false &&
    metadata.streaming == false
  );
}

async function invokeStreamingLikeTheRuntime(handlerFunc, event, context) {
  const chunks = [];
  const responseStream = new Writable({
    write(chunk, _encoding, done) {
      chunks.push(chunk);
      done();
    },
  });
  const result = handlerFunc(event, responseStream, context);
  if (!result || typeof result.then !== 'function') {
    throw new Error('Streaming does not support non-async handlers.');
  }
  await result;
  return JSON.parse(Buffer.concat(chunks).toString('utf8'));
}

function invokeLikeTheRuntime(handlerFunc, event, context) {
  if (handlerFunc[HANDLER_STREAMING] === 'response') {
    return invokeStreamingLikeTheRuntime(handlerFunc, event, context);
  }
  return new Promise((resolve, reject) => {
    let settled = false;
    const succeed = value => {
      if (!settled) {
        settled = true;
        resolve(value);
      }
    };
    const fail = err => {
      if (!settled) {
        settled = true;
        reject(err);
      }
    };
    const callback = (err, value) => (err ? fail(err) : succeed(value));
    try {
      const result = handlerFunc(event, context, callback);
      if (result && typeof result.then === 'function') {
        result.then(succeed, fail);
      }
    } catch (err) {
      fail(err);
    }
  });
}

const memoryExporter = new InMemorySpanExporter();
const tracerProvider = new NodeTracerProvider({
  spanProcessors: [new SimpleSpanProcessor(memoryExporter)],
});

const instrumentation = new AwsLambdaInstrumentation();
if (scenario.applyFix) {
  chooseHandlerWrapperByArity(instrumentation);
}
registerInstrumentations({ instrumentations: [instrumentation], tracerProvider });

const handlerFunc = require(path.join(scenario.taskRoot, 'index.js')).handler;
const original = handlerFunc.__original ?? handlerFunc;

let result = null;
let error = null;
try {
  result = await invokeLikeTheRuntime(
    handlerFunc,
    { orderId: 'o-1', item: { sku: 'sku-1', qty: 1 } },
    {
      functionName: 'callback-warning-test',
      functionVersion: '$LATEST',
      invokedFunctionArn: 'arn:aws:lambda:eu-central-1:123456789012:function:callback-warning-test',
      awsRequestId: 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee',
    }
  );
} catch (e) {
  error = String(e?.message ?? e);
}

await tracerProvider.forceFlush();

const describe = fn => ({
  name: fn.name,
  ...runtimeMetadata(fn),
  runtimeWouldWarn: runtimeWouldWarn(runtimeMetadata(fn)),
});

process.stdout.write(
  JSON.stringify({
    wrapped: handlerFunc.__wrapped === true,
    original: describe(original),
    handler: describe(handlerFunc),
    result,
    error,
    spans: memoryExporter.getFinishedSpans().map(span => ({
      name: span.name,
      scope: span.instrumentationScope.name,
      status: span.status.code,
    })),
  })
);
