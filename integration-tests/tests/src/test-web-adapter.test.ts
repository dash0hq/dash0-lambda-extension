import { randomBytes } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import fetch from 'node-fetch';
import { describe, expect, it, vi } from 'vitest';
import { DASH0_ENDPOINT, DASH0_TOKEN, MAX_ATTEMPTS, RETRY_DELAY_MS, TEST_TIMEOUT_MS } from './config';
import { attributesToObject, getRequestPayload, invokeFunction, RESOURCE_PREFIX } from './utils';

// API Gateway HTTP API v2, sent directly to Lambda. Only the warm call has
// upstream context: the proxy must replace its parent, not just pass it on.
const event = (path: string, traceparent?: string) => JSON.stringify({
    version: '2.0',
    routeKey: `GET ${path}`,
    rawPath: path,
    rawQueryString: '',
    headers: { host: 'example.test', traceparent },
    requestContext: {
        routeKey: `GET ${path}`,
        stage: '$default',
        domainName: 'example.test',
        http: { method: 'GET', path, protocol: 'HTTP/1.1', sourceIp: '127.0.0.1', userAgent: 'integration-test' },
    },
    isBase64Encoded: false,
});

function checkInvocation(spans: any[], functionName: string, invocationId: string, cold: boolean) {
    const root = spans.find(s => s.name === functionName && s.kind === 2 &&
        attributesToObject(s.attributes)['faas.invocation_id'] === invocationId);
    expect(root, `Lambda root for ${invocationId}`).toBeDefined();
    const trace = spans.filter(s => s.traceId === root.traceId);
    const handler = trace.find(s => s.parentSpanId === root.spanId && s.kind === 1 &&
        attributesToObject(s.attributes)['http.request.method'] === 'GET');
    expect(handler, `Lambda handler for ${invocationId}`).toBeDefined();
    expect(attributesToObject(handler.attributes)['faas.invocation_id']).toBe(invocationId);
    expect(attributesToObject(root.attributes)['faas.init_duration'] !== undefined).toBe(cold);

    // The extension's own SERVER span is not evidence of SDK instrumentation.
    const server = trace.find(s => s.kind === 2 && s.parentSpanId === handler.spanId);
    expect(server, `HTTP server under handler for ${invocationId}`).toBeDefined();
    const client = trace.find(s => s.kind === 3 && s.parentSpanId === server.spanId);
    expect(client, `Loopback HTTP client for ${invocationId}`).toBeDefined();
    const child = attributesToObject(client.attributes);
    expect(child['http.response.status_code'] ?? child['http.status_code']).toBe(204);

    for (const span of [root, handler, server]) {
        const attrs = attributesToObject(span.attributes);
        expect(attrs['http.request.method'] ?? attrs['http.method']).toBe('GET');
        expect(attrs['http.response.status_code'] ?? attrs['http.status_code']).toBe(cold ? 200 : 500);
        expect(span.status?.code ?? 0).toBe(cold ? 0 : 2);
    }
    return root;
}

describe.concurrent('Lambda Web Adapter', () => {
    for (const language of ['node', 'python', 'java', 'go']) {
        const functionName = `${RESOURCE_PREFIX}web-adapter-${language}`;
        it(`links cold success and warm failure to the HTTP server in ${functionName}`, async () => {
            const cold = await invokeFunction(functionName, true, false, event('/ok'));
            // Let the extension finish before asking Lambda to reuse this environment.
            await delay(1000);
            const traceId = randomBytes(16);
            const parent = randomBytes(8);
            const traceparent = `00-${traceId.toString('hex')}-${parent.toString('hex')}-01`;
            // HTTP 500 is a successful Lambda invoke. Use the helper's two extra
            // invokes to thaw any SDK batches frozen after the HTTP response.
            const warm = await invokeFunction(functionName, false, false, event('/error', traceparent));

            // SDK spans need not carry faas.invocation_id. Query the service once
            // per attempt and follow the exact trace and parent IDs from each root.
            const query = getRequestPayload(cold);
            query.filter = [{ key: 'service.name', operator: 'is', value: functionName }];
            await vi.waitFor(async () => {
                const response = await fetch(DASH0_ENDPOINT + 'spans', {
                    method: 'POST',
                    headers: { authorization: `Bearer ${DASH0_TOKEN}`, 'content-type': 'application/json' },
                    body: JSON.stringify(query),
                });
                expect(response.ok, response.statusText).toBe(true);
                const payload = await response.json() as any;
                const spans = payload.resourceSpans.flatMap((rs: any) =>
                    rs.scopeSpans.flatMap((ss: any) => ss.spans));
                const first = checkInvocation(spans, functionName, cold, true);
                const second = checkInvocation(spans, functionName, warm, false);
                expect(first.traceId).not.toBe(second.traceId);
                expect(second.traceId).toBe(traceId.toString('base64'));
                expect(second.parentSpanId).toBe(parent.toString('base64'));
            }, { interval: RETRY_DELAY_MS, timeout: RETRY_DELAY_MS * MAX_ATTEMPTS });
        }, TEST_TIMEOUT_MS);
    }
});
