/*
 * A handler that writes `import { request } from 'https'` must get a client span for its
 * outgoing request, as one that writes `import https from 'https'` does. On nodejs26.x
 * the layer once traced only the second form: the bundled `init.mjs` imports `node:https`
 * statically, so Node had already built its ES module namespace when the http
 * instrumentation patched the CommonJS exports, and nothing copied the patched functions
 * into the namespace. Named imports kept the originals. `aws-jwt-verify` imports `request`
 * by name, so its calls went untraced. `opt/node/init.mjs` now calls
 * `syncBuiltinESMExports()` on Node 26.
 *
 * See `iac/lib/integration-tests-stack.ts` for the deployment and
 * `iac/lambdas/node-named-https-import/index.mjs` for the handler. The unit-level
 * reproduction is `opt/node/test/named-builtin-imports.test.ts`; this one runs on the real
 * Lambda runtimes, where CI does not run Node 26 unit tests.
 *
 * The discriminating assertion is `checkHttpSpan`. Without the fix the invocation
 * succeeds and the handler span exists; only the http span is missing.
 */

import { describe, it } from 'vitest';
import { NODE_RUNTIMES } from '../../runtimes';
import { checkHttpSpan, checkLogs, checkMainSpans, invokeFunction, RESOURCE_PREFIX } from './utils';
import { TEST_TIMEOUT_MS } from './config';

const verifyNamedHttpsImport = async (functionName: string) => {
    const invocationPayload = JSON.stringify({ parameter1: 'right' });
    const invocationId = await invokeFunction(functionName, true, false, invocationPayload);

    const { traceId, rootSpanId, handlerSpanId } = await checkMainSpans({
        invocationId,
        functionName,
        handlerScopeName: '@opentelemetry/instrumentation-aws-lambda',
    });

    await checkHttpSpan({
        invocationId,
        functionName,
        traceId,
        parentSpanId: handlerSpanId,
    });

    await checkLogs({
        invocationId,
        functionName,
        traceId,
        parentSpanId: rootSpanId,
        success: true,
        logsToBeChecked: [
            { message: 'START RequestId: ' },
            { message: 'Handler invoked with event:' },
            { message: 'END RequestId: ' },
        ],
    });
};

describe.concurrent("Lambda invocation with `import { request } from 'https'`", () => {
    const runtimes = NODE_RUNTIMES;
    for (const runtime of runtimes) {
        const functionName = `${RESOURCE_PREFIX}named-https-import-${runtime}`;
        it(
            `produces an http span for ${functionName}`,
            async () => {
                console.log(`Starting test for ${functionName}`, new Date().toISOString());
                await verifyNamedHttpsImport(functionName);
            },
            TEST_TIMEOUT_MS
        );
    }
});
