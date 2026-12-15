# Run a web application with Dash0 and AWS Lambda Web Adapter

Use this setup for ZIP functions on a managed Lambda runtime with the [AWS Lambda Web Adapter](https://github.com/aws/aws-lambda-web-adapter) layer. It uses the adapter's buffered response mode. Container images, custom runtime bootstraps and response streaming are outside this setup.

## Keep the server startup script

Start with a working adapter function. Keep the adapter layer, architecture, handler, web port and readiness check. Choose a [Dash0 release](https://github.com/dash0hq/dash0-lambda-extension/releases) that lists Web Adapter support. Add the layer for the application language and configure its [endpoint and credentials](../README.md#required). The integration tests use Web Adapter 1.1.0 (`LambdaAdapterLayerX86:29`).

Use the AWS console or infrastructure code for setup and removal. The Dash0 UI can overwrite the adapter's wrapper without configuring its proxy. Set both variables in the **function configuration**:

```bash
AWS_LAMBDA_EXEC_WRAPPER=/opt/wrapper
AWS_LWA_LAMBDA_RUNTIME_API_PROXY=127.0.0.1:9009
```

Lambda runs one wrapper. Dash0 detects the adapter, prepares application instrumentation, then runs `/opt/bootstrap` for you. The adapter extension starts separately and reads the proxy address before your script runs. Setting it in the script has no effect. If you already use another wrapper or Runtime API proxy, check for a conflict before replacing it.

For example, keep `run.sh` as the Lambda handler and package this file with executable permissions (`chmod +x run.sh`):

```sh
#!/bin/sh
exec node server.cjs
```

Use the command that starts your server and preserve the environment:

| Layer | Example startup command | How the application loads instrumentation |
| --- | --- | --- |
| Node.js | `exec node server.cjs` | `NODE_OPTIONS` imports the Dash0 preload. |
| Python | `exec python3 server.py` | `PYTHONPATH` makes the layer's `sitecustomize` load before the framework. Avoid `python -S` or isolated mode. |
| Java | `exec java -jar app.jar` | `JAVA_TOOL_OPTIONS` loads the Java agent. |
| Manual | `exec ./server` | Supply your own OpenTelemetry SDK, extract W3C trace context and export OTLP/HTTP traces to `http://127.0.0.1:9009/v1/traces`. See the [Go example](../integration-tests/iac/lambdas/go-manual/web-adapter/main.go). |

## Check one request end to end

Send an HTTP request through API Gateway, a Function URL or an Application Load Balancer. In Dash0, open the trace for the Lambda invocation. Expect the function span, its `handler` child, then the framework's HTTP server span. An instrumented outbound request should appear under that server span. The extension creates `handler` because the adapter runs a server rather than calling a language-specific Lambda handler.

| Symptom | What to check |
| --- | --- |
| Lambda tries to import `run.sh` or cannot find the handler | Check the adapter layer and architecture. Both `/opt/extensions/lambda-adapter` and `/opt/bootstrap` must be executable. Check the startup script's permissions and interpreter. |
| HTTP works but invocation details are missing | Check `AWS_LWA_LAMBDA_RUNTIME_API_PROXY` on the function. Do not change `AWS_LWA_PORT` to `9009`: the web server normally listens on `8080`. |
| Only Lambda spans appear | Check `/opt/wrapper`, the startup environment and any instrumentation opt-outs. Send another request: Lambda can freeze a server before the SDK exports its batch. |
| The server starts a separate trace | Keep the default `tracecontext,baggage` propagators. A custom X-Ray propagator can replace the handler's `traceparent` with the adapter's X-Ray context. |

## Switch to logs only or remove Dash0

For a standard adapter setup, restore `AWS_LAMBDA_EXEC_WRAPPER=/opt/bootstrap` and remove the proxy setting you added for Dash0. Keep the adapter layer and handler. For logs only, keep the Dash0 layer and set `DASH0_DISABLE_TELEMETRY_TRACES=true`. For removal, detach the Dash0 layer and remove its settings in the same configuration update. Leaving the proxy pointed at a removed extension prevents the adapter from fetching invocations.
