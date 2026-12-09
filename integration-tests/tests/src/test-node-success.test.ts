import { describe, expect } from 'vitest';
import { NODE_RUNTIMES } from '../../runtimes';
import {
    checkHttpSpan,
    checkLogs,
    checkMainSpans,
    checkMetrics,
    checkOverheadSpan,
    getAttributesMap,
    LogToCheck,
    invokeFunction,
    runAllTests,
} from "./utils";


const verifySuccessInvocation = async (functionName: string, invocationEnd: boolean, traced: boolean) => {
    const invocationPayload = JSON.stringify({ parameter1: 'right', masked_field: 'this should not be seen!' });
    const invocationId = await invokeFunction(functionName, invocationEnd, false, invocationPayload);

    const handlerScopeName = traced ? "@opentelemetry/instrumentation-aws-lambda" : "opentelemetry.instrumentation.aws_lambda";
    const { traceId, rootSpanId, handlerSpanId, resource } = await checkMainSpans({
        invocationId,
        functionName,
        handlerScopeName,
    });

    // Verify MASKED_FIELD is masked in resource attributes
    const resourceAttributes = getAttributesMap(resource.attributes);
    expect(resourceAttributes['process.environment_variable.MASKED_FIELD'].stringValue).toEqual('****');

    let httpSpanId: string | undefined = undefined;
    if (traced) {
        httpSpanId = await checkHttpSpan({
            invocationId,
            functionName,
            traceId,
            parentSpanId: handlerSpanId,
        });
    }

    const logsToBeChecked: LogToCheck[] = [
        { message: 'START RequestId: ' },
        { message: "Handler invoked with event:" },
        { message: "let's parse this as a warning", severity: "warn" },
        // Verifies the extension strips the `<timestamp>\t<requestId>\tINFO\t` Node
        // prefix so the backend recognizes the line as JSON and parses it into log
        // attributes (emptying the body); otherwise the JSON parse would fail and the
        // content would stay in the body. Asserted against the attributes accordingly.
        { message: JSON.stringify({ jsonLog: true, value: "parsed" }), isJson: true },
        // The extension leaves severity unset for unprefixed lines; the backend infers
        // ERROR (17) from the JSON `level` field but sets only the number, not the text.
        { message: JSON.stringify({ jsonSeverity: "inferred" }), isJson: true, severity: "", severityNumber: 17 },
        // The extension sends ERROR from console.error's prefix, but the backend lets the
        // JSON `level: "info"` set the severity of a JSON line.
        { message: JSON.stringify({ consoleMethod: "error" }), isJson: true, severity: "info", severityNumber: 9 },
        { message: 'END RequestId: ' },
        { message: JSON.stringify({ name: "dash0_payload", type: "lambda_event", message: { parameter1: "right", masked_field: "****" } }), isJson: true, attributes: { "dash0.faas.payload_type": "lambda_event" } },
        { message: JSON.stringify({ name: "dash0_payload", type: "lambda_return_value", message: { statusCode: 200 } }), isJson: true, attributes: { "dash0.faas.payload_type": "lambda_return_value" } },
    ]
    if (traced) {
        logsToBeChecked.push(
            // masked_field is masked by the Node distro, not the extension: the stack sets
            // DASH0_MASK_RULES, which opt/shared.sh maps onto the distro's masking config.
            { message: JSON.stringify({ name: "dash0_payload", type: "http_request_body", message: { title: "foo", body: "bar", userId: 1, masked_field: "****" } }), isJson: true, spanId: httpSpanId, attributes: { "dash0.faas.payload_type": "http_request_body" } },
            { message: JSON.stringify({ name: "dash0_payload", type: "http_response_body" }), isJson: true, spanId: httpSpanId, attributes: { "dash0.faas.payload_type": "http_response_body" } },
        );
    }
    if (!invocationEnd) {
        logsToBeChecked.push({ message: 'REPORT RequestId: ' });
    }
    await checkLogs({
        invocationId,
        functionName,
        traceId,
        parentSpanId: rootSpanId,
        success: true,
        logsToBeChecked,
    });

    // Overhead span is sent on the next invocation; trigger one if needed
    if (invocationEnd) {
        await invokeFunction(functionName, true, false);
    }
    await checkOverheadSpan({
        invocationId,
        functionName,
        traceId,
        rootSpanId,
    });

    await checkMetrics({
        functionName,
        metricNames: ['faas.invoke_duration', 'dash0.faas.billed_duration', 'faas.mem_usage', 'faas.init_duration'],
    });
}

describe.concurrent('Lambda invocation', () => {
    const runtimes = NODE_RUNTIMES;
    runAllTests('success', runtimes, verifySuccessInvocation);
});
