import fetch from 'node-fetch';
import { setTimeout as delay } from 'node:timers/promises';
import { describe, expect, it } from 'vitest';
import { NODE_RUNTIMES } from '../../runtimes';
import { DASH0_ENDPOINT, DASH0_TOKEN, MAX_ATTEMPTS, RETRY_DELAY_MS, TEST_TIMEOUT_MS } from './config';
import { getAttributesMap, getRequestPayload, invokeFunction, RESOURCE_PREFIX } from './utils';
import { fetchProducerSpans, getLambdaScopeName } from './utils-tracing-scenarios';

const fetchTelemetry = async (signal: 'spans' | 'logs', request: ReturnType<typeof getRequestPayload>) => {
    const response = await fetch(DASH0_ENDPOINT + signal, {
        method: 'POST',
        headers: {
            accept: 'application/json',
            authorization: `Bearer ${DASH0_TOKEN}`,
            'content-type': 'application/json',
        },
        body: JSON.stringify(request),
    });
    expect(response.ok).toBe(true);
    return await response.json() as any;
};

// Outgoing payloads stay on their spans. DASH0_CREATE_PAYLOAD_LOG_RECORDS only controls the
// Lambda event and return value logs, so both modes must produce the same SQS span attributes.
describe.concurrent('SQS send and receive payloads', () => {
    for (const runtime of NODE_RUNTIMES) {
        for (const enabled of [true, false]) {
            const mode = enabled ? 'enabled' : 'disabled';
            it(`keeps send and receive payloads on spans with payload logs ${mode} on ${runtime}`, async ({ expect }) => {
                const functionName = `${RESOURCE_PREFIX}tracing-sqs-payloads-${mode}-${runtime}`;
                const invocationId = await invokeFunction(functionName, true, false);
                // Supplementary spans and logs may flush on the next invocation.
                await delay(8000);
                await invokeFunction(functionName, true, false);
                const { traceId } = await fetchProducerSpans(invocationId, getLambdaScopeName(functionName));
                const logRequest = getRequestPayload(invocationId);
                const spanRequest = {
                    ...logRequest,
                    filter: [{ operator: 'is', key: 'service.name', value: functionName }],
                };

                const readAndCheck = async () => {
                    const [spanExport, logExport] = await Promise.all([
                        fetchTelemetry('spans', spanRequest),
                        fetchTelemetry('logs', logRequest),
                    ]);
                    const spans = (spanExport.resourceSpans ?? []).flatMap((rs: any) =>
                        rs.scopeSpans.flatMap((ss: any) => ss.spans)
                    ).filter((span: any) => span.traceId === traceId);
                    const operations = spans.filter((span: any) =>
                        ['SendMessage', 'SendMessageBatch', 'ReceiveMessage'].includes(getAttributesMap(span.attributes)['rpc.method']?.stringValue)
                    );
                    expect(operations.map((span: any) => getAttributesMap(span.attributes)['rpc.method'].stringValue).sort())
                        .toEqual(['ReceiveMessage', 'SendMessage', 'SendMessageBatch']);

                    for (const span of operations) {
                        const attrs = getAttributesMap(span.attributes);
                        const method = attrs['rpc.method'].stringValue;
                        if (method === 'ReceiveMessage') {
                            expect(attrs['messaging.publish.body']).toBeUndefined();
                            const body = JSON.parse(attrs['messaging.consume.body']?.stringValue);
                            expect(body.Messages).toHaveLength(1);
                            expect(body.Messages[0].Body).toBe('****');
                        } else {
                            expect(attrs['messaging.consume.body']).toBeUndefined();
                            const body = JSON.parse(attrs['messaging.publish.body']?.stringValue);
                            expect(body.QueueUrl.endsWith(`/${functionName}`)).toBe(true);
                            if (method === 'SendMessage') {
                                expect(body.MessageBody).toBe('****');
                            } else {
                                expect(body.Entries).toMatchObject([
                                    { Id: 'order-a', MessageBody: '****' },
                                    { Id: 'order-b', MessageBody: '****' },
                                ]);
                            }
                        }
                    }
                    expect(JSON.stringify(operations)).not.toContain('payload-single-secret');
                    expect(JSON.stringify(operations)).not.toContain('payload-batch-secret');

                    const logs = (logExport.resourceLogs ?? []).flatMap((rl: any) =>
                        rl.scopeLogs.flatMap((sl: any) => sl.logRecords)
                    );
                    // Absence is meaningful only after real telemetry for this invocation arrived.
                    expect(logs.some((log: any) => log.body?.stringValue?.includes(`REPORT RequestId: ${invocationId}`))).toBe(true);
                    const payloadTypes = logs
                        .map((log: any) => getAttributesMap(log.attributes ?? [])['dash0.faas.payload_type']?.stringValue)
                        .filter((type: string | undefined) => type !== undefined);
                    expect(payloadTypes.filter((type: string) => type.startsWith('messaging_'))).toHaveLength(0);
                    if (!enabled) {
                        expect(payloadTypes).toHaveLength(0);
                    }
                };

                await expect.poll(readAndCheck, {
                    interval: RETRY_DELAY_MS,
                    timeout: MAX_ATTEMPTS * RETRY_DELAY_MS,
                }).toBeUndefined();
                // Allow delayed ingestion after the REPORT before checking absence again.
                // Do not retry this final check: an unexpected payload log must fail the test.
                await delay(2 * RETRY_DELAY_MS);
                await readAndCheck();
            }, TEST_TIMEOUT_MS);
        }
    }
});
