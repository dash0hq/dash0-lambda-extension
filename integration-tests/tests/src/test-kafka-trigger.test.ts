import { describe, expect, it } from 'vitest';
import { JAVA_RUNTIMES, NODE_RUNTIMES, PYTHON_RUNTIMES } from '../../runtimes';
import { TEST_TIMEOUT_MS } from './config';
import { checkMainSpans, getAttributesMap, invokeFunction, RESOURCE_PREFIX } from './utils';

// The extension reads the trigger from the event alone, so invoking a function
// directly with a Kafka event needs no Kafka cluster. The topic name matches
// the default `.*key.*` mask rule, which masks its records in the stored event.
const record = (offset: number) => ({
    topic: 'dealer-api-keys',
    partition: 3,
    offset,
    timestamp: 1545084650987,
    timestampType: 'CREATE_TIME',
    value: 'SGVsbG8=',
    headers: [],
});
const kafkaEvent = JSON.stringify({
    eventSource: 'SelfManagedKafka',
    bootstrapServers: 'broker-1:9092,broker-2:9092',
    records: { 'dealer-api-keys-3': [record(1), record(2), record(3)] },
});

const scenarios = [
    { runtime: NODE_RUNTIMES[NODE_RUNTIMES.length - 1], handlerScopeName: '@opentelemetry/instrumentation-aws-lambda' },
    { runtime: PYTHON_RUNTIMES[PYTHON_RUNTIMES.length - 1], handlerScopeName: 'opentelemetry.instrumentation.aws_lambda' },
    { runtime: JAVA_RUNTIMES[JAVA_RUNTIMES.length - 1], handlerScopeName: 'io.opentelemetry.aws-lambda-events-2.2' },
];

describe.concurrent('Self-managed Kafka trigger', () => {
    for (const { runtime, handlerScopeName } of scenarios) {
        const functionName = `${RESOURCE_PREFIX}${runtime}-success-true-invocation-end-true-x86_64`;
        it(`adds messaging attributes to the handler span on ${runtime}`, async () => {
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
        }, TEST_TIMEOUT_MS);
    }
});
