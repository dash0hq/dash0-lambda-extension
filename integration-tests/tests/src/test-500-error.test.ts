import { describe, expect, it } from 'vitest';
import {
    checkMainSpans,
    getAttributesMap,
    invokeFunction,
    RESOURCE_PREFIX,
} from "./utils";
import { TEST_TIMEOUT_MS } from "./config";
import { PYTHON_RUNTIMES } from "../../runtimes";

// A REST API (v1) proxy integration event. The function returns the status
// code given in the query string.
const apiGatewayEvent = (status: number) => JSON.stringify({
    httpMethod: 'GET',
    path: '/',
    resource: '/',
    requestContext: {},
    queryStringParameters: { status: String(status) },
});

const expectUnset = (span: any) => {
    expect(span.status?.code ?? 0).toEqual(0); // UNSET
    expect(span.events ?? []).toHaveLength(0);
    expect(getAttributesMap(span.attributes)['error.type']).toBeUndefined();
};

const getSpans = (functionName: string, invocationId: string) => checkMainSpans({
    invocationId,
    functionName,
    handlerScopeName: 'opentelemetry.instrumentation.aws_lambda',
});

// HTTP semantic conventions: a 5xx marks the SERVER span as an error.
const verify500Error = async (functionName: string) => {
    const invocationId = await invokeFunction(functionName, true, false, apiGatewayEvent(500));
    const { handlerSpan, rootSpan } = await getSpans(functionName, invocationId);

    for (const span of [handlerSpan, rootSpan]) {
        expect(span.status.code).toEqual(2); // ERROR
        expect(span.status.message).toEqual('500');
        const attrs = getAttributesMap(span.attributes);
        expect(attrs['error.type'].stringValue).toEqual('500');
        expect(attrs['http.response.status_code'].intValue).toEqual('500');
    }

    // Handler span should have an exception event with the right attributes
    expect(handlerSpan.events.length).toEqual(1);
    const exceptionEvent = handlerSpan.events[0];
    expect(exceptionEvent.name).toEqual('exception');
    const eventAttrs = getAttributesMap(exceptionEvent.attributes);
    expect(eventAttrs['exception.type'].stringValue).toEqual('500');
    expect(eventAttrs['exception.message'].stringValue).toEqual('Internal Server Error');
    expect(eventAttrs['exception.escaped'].stringValue).toEqual('False');
};

// HTTP semantic conventions: a 4xx leaves the SERVER span UNSET.
const verify404Unset = async (functionName: string) => {
    const invocationId = await invokeFunction(functionName, true, false, apiGatewayEvent(404));
    const { handlerSpan, rootSpan } = await getSpans(functionName, invocationId);

    for (const span of [handlerSpan, rootSpan]) {
        expectUnset(span);
        expect(getAttributesMap(span.attributes)['http.response.status_code'].intValue).toEqual('404');
    }
};

// Lambda ignores a statusCode returned to a non-HTTP invoke, and so does the extension.
const verifyNonHttpUnset = async (functionName: string) => {
    const invocationId = await invokeFunction(functionName, true, false);
    const { handlerSpan, rootSpan } = await getSpans(functionName, invocationId);

    for (const span of [handlerSpan, rootSpan]) {
        expectUnset(span);
        expect(getAttributesMap(span.attributes)['http.response.status_code']).toBeUndefined();
    }
};

describe.concurrent('Lambda HTTP status code', () => {
    const runtimes = PYTHON_RUNTIMES;

    for (const runtime of runtimes) {
        for (const traced of [true, false]) {
            const suffix = traced ? runtime : `untraced-${runtime}`;
            const functionName = `${RESOURCE_PREFIX}apigw-error-500-${suffix}`;
            it(
                `returns error status for a 500 from ${functionName}`,
                async () => {
                    console.log(`Starting test for ${functionName}`, new Date().toISOString());
                    await verify500Error(functionName);
                },
                TEST_TIMEOUT_MS,
            );
            it(
                `leaves status unset for a 404 from ${functionName}`,
                async () => {
                    console.log(`Starting 404 test for ${functionName}`, new Date().toISOString());
                    await verify404Unset(functionName);
                },
                TEST_TIMEOUT_MS,
            );
            it(
                `leaves status unset for a non-HTTP invoke of ${functionName}`,
                async () => {
                    console.log(`Starting non-HTTP test for ${functionName}`, new Date().toISOString());
                    await verifyNonHttpUnset(functionName);
                },
                TEST_TIMEOUT_MS,
            );
        }
    }
});
