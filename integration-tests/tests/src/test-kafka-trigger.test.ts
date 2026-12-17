import { describe, expect, it } from 'vitest';
import { JAVA_RUNTIMES, NODE_RUNTIMES, PYTHON_RUNTIMES } from '../../runtimes';
import { TEST_TIMEOUT_MS } from './config';
import { checkMainSpans, getAttributesMap, invokeFunction, RESOURCE_PREFIX } from './utils';

// The extension reads the trigger from the event alone, so invoking a function
// directly with a Kafka event needs no Kafka cluster. The topic name matches
// the default `.*key.*` mask rule, which masks its records in the stored event.
// Lambda delivers Kafka header values as byte arrays.
const PRODUCER_TRACE_ID = '4bf92f3577b34da6a3ce929d0e0e4736';
const PRODUCER_SPAN_ID = '00f067aa0ba902b7';
const traceparentHeader = { traceparent: [...Buffer.from(`00-${PRODUCER_TRACE_ID}-${PRODUCER_SPAN_ID}-01`)] };
const record = (offset: number, headers: object[] = []) => ({
    topic: 'dealer-api-keys',
    partition: 3,
    offset,
    timestamp: 1545084650987,
    timestampType: 'CREATE_TIME',
    value: 'SGVsbG8=',
    headers,
});
const kafkaEvent = JSON.stringify({
    eventSource: 'SelfManagedKafka',
    bootstrapServers: 'broker-1:9092,broker-2:9092',
    records: { 'dealer-api-keys-3': [record(1), record(2, [traceparentHeader]), record(3)] },
});

const scenarios = [
    { runtime: NODE_RUNTIMES[NODE_RUNTIMES.length - 1], handlerScopeName: '@opentelemetry/instrumentation-aws-lambda' },
    { runtime: PYTHON_RUNTIMES[PYTHON_RUNTIMES.length - 1], handlerScopeName: 'opentelemetry.instrumentation.aws_lambda' },
    { runtime: JAVA_RUNTIMES[JAVA_RUNTIMES.length - 1], handlerScopeName: 'io.opentelemetry.aws-lambda-events-2.2' },
];

describe.concurrent('Self-managed Kafka trigger', () => {
    for (const { runtime, handlerScopeName } of scenarios) {
        const functionName = `${RESOURCE_PREFIX}kafka-trigger-${runtime}`;
        it(`adds messaging attributes and span links to the handler span on ${runtime}`, async () => {
            const invocationId = await invokeFunction(functionName, true, false, kafkaEvent);
            const { handlerSpan } = await checkMainSpans({ invocationId, functionName, handlerScopeName });

            const attrs = getAttributesMap(handlerSpan.attributes);
            expect(attrs['faas.trigger']?.stringValue).toEqual('SelfManagedKafka');
            expect(attrs['messaging.system']?.stringValue).toEqual('kafka');
            expect(attrs['messaging.operation.type']?.stringValue).toEqual('process');
            expect(attrs['messaging.destination.name']?.stringValue).toEqual('dealer-api-keys');
            expect(attrs['messaging.destination.partition.id']?.stringValue).toEqual('3');
            expect(attrs['messaging.batch.message_count']?.intValue).toEqual('3');
            expect(attrs['dash0.faas.record_count']?.intValue).toEqual('3');

            expect(handlerSpan.links).toHaveLength(1);
            const [link] = handlerSpan.links;
            // The Dash0 API returns link IDs base64-encoded.
            expect(link.traceId).toEqual(Buffer.from(PRODUCER_TRACE_ID, 'hex').toString('base64'));
            expect(link.spanId).toEqual(Buffer.from(PRODUCER_SPAN_ID, 'hex').toString('base64'));
            const linkAttrs = getAttributesMap(link.attributes);
            expect(linkAttrs['messaging.destination.partition.id']?.stringValue).toEqual('3');
            expect(linkAttrs['kafka.offset']?.intValue).toEqual('2');
        }, TEST_TIMEOUT_MS);
    }
});
