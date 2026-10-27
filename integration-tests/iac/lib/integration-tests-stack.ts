import * as cdk from 'aws-cdk-lib';
import { Construct } from 'constructs';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import * as ecr_assets from 'aws-cdk-lib/aws-ecr-assets';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as logs from 'aws-cdk-lib/aws-logs';
import * as apigateway from 'aws-cdk-lib/aws-apigateway';
import * as secretsmanager from 'aws-cdk-lib/aws-secretsmanager';
import * as cr from 'aws-cdk-lib/custom-resources';
import * as lambdaNodejs from 'aws-cdk-lib/aws-lambda-nodejs';
import * as path from 'path';
import { execSync } from 'child_process';
import { PythonTracingScenariosStack, createPythonCode } from './python-tracing-scenarios-stack';
import { NodeTracingScenariosStack } from './node-tracing-scenarios-stack';
import { JavaTracingScenariosStack } from './java-tracing-scenarios-stack';
import { DbTestingStack } from './db-testing-stack';
import { PYTHON_CDK_RUNTIMES, NODE_CDK_RUNTIMES, JAVA_CDK_RUNTIMES } from './runtime-utils';

function getLatestLayerVersion(scope: Construct, id: string, layerName: string): lambda.ILayerVersion {
  const stack = cdk.Stack.of(scope);

  const latestVersion = new cr.AwsCustomResource(scope, `${id}LatestVersion`, {
    onUpdate: {
      service: 'Lambda',
      action: 'listLayerVersions',
      parameters: {
        LayerName: `arn:aws:lambda:${stack.region}:${stack.account}:layer:${layerName}`,
        MaxItems: 1,
      },
      physicalResourceId: cr.PhysicalResourceId.of(Date.now().toString()),
    },
    policy: cr.AwsCustomResourcePolicy.fromSdkCalls({
      resources: cr.AwsCustomResourcePolicy.ANY_RESOURCE,
    }),
  });

  const layerArn = `arn:aws:lambda:${stack.region}:${stack.account}:layer:${layerName}:${latestVersion.getResponseField('LayerVersions.0.Version')}`;

  return lambda.LayerVersion.fromLayerVersionArn(scope, id, layerArn);
}

interface SubStackProps extends cdk.NestedStackProps {
  role: iam.Role;
  layer: lambda.ILayerVersion;
  logGroup: logs.ILogGroup;
  prefix: string;
  dash0TokenSecretArn?: string;
}

function createLambdas(
    scope: Construct,
    runtimes: lambda.Runtime[],
    layer: lambda.ILayerVersion,
    role: iam.Role,
    logGroup: logs.ILogGroup,
    prefix: string,
    overrides?: { handler?: string; code?: lambda.Code; memorySize?: number; dash0TokenSecretArn?: string }
) {
  const latestRuntime = runtimes[runtimes.length - 1];
  for (const runtime of runtimes) {
    const variants = [
      { architecture: lambda.Architecture.X86_64, label: lambda.Architecture.X86_64.name, next: false },
      { architecture: lambda.Architecture.ARM_64, label: lambda.Architecture.ARM_64.name, next: false },
    ];
    if (runtime === latestRuntime) {
      // DASH0_NEXT preview: the latest runtime once more on x86_64, with the flag on.
      // "next" takes the architecture's place in the name to stay within 64 characters.
      variants.push({ architecture: lambda.Architecture.X86_64, label: "next", next: true });
    }
    for (const { architecture, label, next } of variants) {
      for (const invocationEnd of ["true", "false"]) {
        for (const traced of ["true", "false"]) {
          for (const scenario of ["success", "timeout", "outofmemory", "importerror", "exception"]) {
            if (runtime.family === lambda.RuntimeFamily.NODEJS && scenario === "outofmemory") {
              // seems to be impossible to make nodejs lambda run out of memory in a reliable way
              // essentially it ends up throwing a timeout instead
              continue;
            }
            if (runtime.family === lambda.RuntimeFamily.JAVA && (scenario === "importerror" || scenario === "outofmemory")) {
              continue;
            }
            const runtimeName = runtime.name.replace(/\./g, '-');
            const useSecretManager = overrides?.dash0TokenSecretArn
                && runtime === latestRuntime
                && scenario === "success";
            const environment: any = {
              AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
              DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
              DASH0_EXTENSION_LOG_LEVEL: "info",
              DASH0_SEND_ON_INVOCATION_END: invocationEnd,
            };
            if (next) {
              environment["DASH0_NEXT"] = "true";
            }
            if (useSecretManager) {
              environment["DASH0_TOKEN_SECRET_ARN"] = overrides!.dash0TokenSecretArn!;
            } else {
              environment["DASH0_TOKEN"] = process.env.DASH0_DEV_API_TOKEN!;
            }
            if (traced === "false") {
              environment["DASH0_DISABLE_AUTO_INSTRUMENTATION"] = "true";
            }
            if (scenario === "timeout") {
              environment["SLEEP_DURATION_MS"] = "20000";
            }
            if (runtime.family === lambda.RuntimeFamily.NODEJS) {
              environment["DASH0_MASK_RULES"] = '[".*masked_field.*"]';
              environment["MASKED_FIELD"] = 'sensitive information';
            }

            const functionName = `${prefix}${runtimeName}-${scenario}-${traced}-invocation-end-${invocationEnd}-${label}`;
            const handler = overrides?.handler ?? `${scenario}.handler`;
            const code = overrides?.code ?? lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node'));
            // DASH0_NEXT needs at least 256 MB (see README).
            const memorySize = overrides?.memorySize ?? (next ? 256 : 128);

            // Python 3.14 + the dash0 distribution's import graph is slow enough that
            // Lambda's recovery init (phase=invoke) can't run to completion within the
            // default 10s, so failure-mode tests see `timeout` instead of the expected
            // error type. Give those scenarios more headroom on 3.14 only.
            const timeoutSeconds =
              runtime === lambda.Runtime.PYTHON_3_14 &&
              (scenario === "importerror" || scenario === "outofmemory")
                ? 30
                : 10;

            new lambda.Function(scope, functionName, {
              functionName: functionName,
              runtime: runtime,
              memorySize,
              handler,
              architecture: architecture,
              timeout: cdk.Duration.seconds(timeoutSeconds),
              code,
              layers: [layer],
              role: role,
              environment,
              logGroup: logGroup,
              loggingFormat: lambda.LoggingFormat.TEXT,
            });
          }
        }
      }
    }
  }
}

/**
 * A function that runs about 4 s with DASH0_FLUSH_INTERVAL=1000, so the
 * extension flushes logs while the invocation is still running.
 * OTEL_BSP_SCHEDULE_DELAY makes the distro export the child span early.
 */
function createEarlyFlushLambda(
    scope: Construct,
    props: SubStackProps,
    name: string,
    runtime: lambda.Runtime,
    options: { handler: string; code: lambda.Code; memorySize: number; xray?: lambda.Tracing },
): lambda.Function {
  const environment: Record<string, string> = {
    AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
    DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
    DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
    DASH0_EXTENSION_LOG_LEVEL: "info",
    DASH0_FLUSH_INTERVAL: "1000",
    OTEL_BSP_SCHEDULE_DELAY: "200",
  };
  if (options.xray) {
    environment["DASH0_XRAY_TRACES_ENABLED"] = "true";
  }
  return new lambda.Function(scope, name, {
    functionName: `${props.prefix}${name}`,
    runtime,
    memorySize: options.memorySize,
    handler: options.handler,
    architecture: lambda.Architecture.X86_64,
    timeout: cdk.Duration.seconds(30),
    code: options.code,
    layers: [props.layer],
    role: props.role,
    environment,
    tracing: options.xray,
    logGroup: props.logGroup,
    loggingFormat: lambda.LoggingFormat.TEXT,
  });
}

/**
 * A success-handler function that only test-kafka-trigger invokes, with a
 * Kafka event. Sharing a function with another suite would race for its cold
 * start, which the init span assertions in checkMainSpans need.
 */
function createKafkaTriggerLambda(
    scope: Construct,
    props: SubStackProps,
    runtime: lambda.Runtime,
    options: { handler: string; code: lambda.Code; memorySize: number },
): lambda.Function {
  const name = `kafka-trigger-${runtime.name.replace(/\./g, '-')}`;
  return new lambda.Function(scope, name, {
    functionName: `${props.prefix}${name}`,
    runtime,
    memorySize: options.memorySize,
    handler: options.handler,
    architecture: lambda.Architecture.X86_64,
    timeout: cdk.Duration.seconds(10),
    code: options.code,
    layers: [props.layer],
    role: props.role,
    environment: {
      AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
      DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
      DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
      DASH0_EXTENSION_LOG_LEVEL: "info",
      DASH0_SEND_ON_INVOCATION_END: "true",
    },
    logGroup: props.logGroup,
    loggingFormat: lambda.LoggingFormat.TEXT,
  });
}

/**
 * A function with DASH0_MASK_IN_EXTENSION=true that sends payloads its distro does not mask, so
 * a `****` in Dash0 can only come from the extension (test-masking-in-extension.test.ts).
 * Masking is runtime-agnostic in the extension, so one runtime and architecture per family.
 */
function createMaskingInExtensionLambda(
    scope: Construct,
    props: SubStackProps,
    family: string,
    runtime: lambda.Runtime,
    handler: string,
    code: lambda.Code,
    memorySize = 128,
) {
  new lambda.Function(scope, `masking-in-extension-${family}`, {
    functionName: `${props.prefix}masking-in-extension-${family}`,
    runtime,
    memorySize,
    handler,
    architecture: lambda.Architecture.X86_64,
    timeout: cdk.Duration.seconds(15),
    code,
    layers: [props.layer],
    role: props.role,
    environment: {
      AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
      DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
      DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
      DASH0_EXTENSION_LOG_LEVEL: 'info',
      DASH0_MASK_IN_EXTENSION: 'true',
    },
    logGroup: props.logGroup,
    loggingFormat: lambda.LoggingFormat.TEXT,
  });
}

class PythonStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: SubStackProps) {
    super(scope, id, props);

    const runtimes = PYTHON_CDK_RUNTIMES;

    const pythonCode = createPythonCode();

    createLambdas(this, runtimes, props.layer, props.role, props.logGroup, props.prefix, {
      code: pythonCode,
      dash0TokenSecretArn: props.dash0TokenSecretArn,
    });
    createKafkaTriggerLambda(this, props, runtimes[runtimes.length - 1], {
      handler: 'success.handler', code: pythonCode, memorySize: 128,
    });

    createMaskingInExtensionLambda(
        this, props, 'python', runtimes[runtimes.length - 1], 'masking_in_extension.handler', pythonCode,
    );

    // Dependency conflict test lambdas
    const dependencyConflictCode = lambda.Code.fromAsset(
      path.join(__dirname, '../lambdas/python/dependency-conflict'),
      {
        bundling: {
          image: lambda.Runtime.PYTHON_3_12.bundlingImage,
          command: [
            'bash', '-c',
            'pip install -r requirements.txt -t /asset-output && cp -au . /asset-output',
          ],
        },
      },
    );

    const dependencyConflictRuntimes = runtimes.filter(r => r !== lambda.Runtime.PYTHON_3_14);
    for (const runtime of dependencyConflictRuntimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambda.Function(this, `dependency-conflict-${runtimeName}`, {
        functionName: `${props.prefix}dependency-conflict-${runtimeName}`,
        runtime,
        memorySize: 128,
        handler: 'handler.handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        code: dependencyConflictCode,
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
          DASH0_EXTENSION_LOG_LEVEL: 'info',
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    // Payload truncation test lambda. Truncation happens in the extension's
    // runtime proxy and is runtime-agnostic, so a single runtime/architecture
    // is enough. No DASH0_MASK_RULES override: the default masking rules must
    // apply so the test can verify masking runs before truncation.
    new lambda.Function(this, 'payload-truncation', {
      functionName: `${props.prefix}payload-truncation`,
      runtime: lambda.Runtime.PYTHON_3_13,
      // 256MB: the worst-case test sends a ~3.3MB event of 100k strings,
      // which the Python runtime parses into memory alongside the distro
      memorySize: 256,
      handler: 'payload_truncation.handler',
      architecture: lambda.Architecture.X86_64,
      timeout: cdk.Duration.seconds(10),
      code: pythonCode,
      layers: [props.layer],
      role: props.role,
      environment: {
        AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
        DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
        DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
        DASH0_EXTENSION_LOG_LEVEL: 'info',
      },
      logGroup: props.logGroup,
      loggingFormat: lambda.LoggingFormat.TEXT,
    });

    // API Gateway lambdas that always return 500
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      for (const traced of [true, false]) {
        const suffix = traced ? runtimeName : `untraced-${runtimeName}`;
        const environment: Record<string, string> = {
          AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
          DASH0_EXTENSION_LOG_LEVEL: 'info',
        };
        if (!traced) {
          environment['DASH0_DISABLE_AUTO_INSTRUMENTATION'] = 'true';
        }

        const fn = new lambda.Function(this, `apigw-error-500-${suffix}`, {
          functionName: `${props.prefix}apigw-error-500-${suffix}`,
          runtime,
          memorySize: 128,
          handler: 'error_500.handler',
          architecture: lambda.Architecture.X86_64,
          timeout: cdk.Duration.seconds(10),
          code: pythonCode,
          layers: [props.layer],
          role: props.role,
          environment,
          logGroup: props.logGroup,
          loggingFormat: lambda.LoggingFormat.TEXT,
        });

        new apigateway.LambdaRestApi(this, `ApiGw500-${suffix}`, {
          restApiName: `${props.prefix}apigw-error-500-${suffix}`,
          handler: fn,
          proxy: true,
          // REGIONAL avoids the account-wide 120-per-region quota on EDGE-type
          // APIs, which every concurrently open PR's integration-test stack
          // otherwise eats into (17 REST APIs per stack).
          endpointConfiguration: { types: [apigateway.EndpointType.REGIONAL] },
        });
      }
    }
  }
}

class NodeStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: SubStackProps) {
    super(scope, id, props);

    const runtimes = NODE_CDK_RUNTIMES;

    createLambdas(this, runtimes, props.layer, props.role, props.logGroup, props.prefix, {
      dash0TokenSecretArn: props.dash0TokenSecretArn,
    });

    const latestNode = runtimes[runtimes.length - 1];
    const latestNodeName = latestNode.name.replace(/\./g, '-');
    const nodeCode = lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node'));
    createKafkaTriggerLambda(this, props, latestNode, {
      handler: 'success.handler', code: nodeCode, memorySize: 128,
    });
    createEarlyFlushLambda(this, props, `early-flush-${latestNodeName}`, latestNode, {
      handler: 'early_flush.handler', code: nodeCode, memorySize: 128,
    });
    createEarlyFlushLambda(this, props, `early-flush-xray-${latestNodeName}`, latestNode, {
      handler: 'early_flush.handler', code: nodeCode, memorySize: 128, xray: lambda.Tracing.ACTIVE,
    });
    // PassThrough behind a traced REST API: API Gateway samples the request
    // and Lambda records no function segment, so INVOKE and the runtime carry
    // the same Parent, API Gateway's subsegment.
    const passThrough = createEarlyFlushLambda(this, props, `early-flush-xray-passthrough-${latestNodeName}`, latestNode, {
      handler: 'early_flush.handler', code: nodeCode, memorySize: 128, xray: lambda.Tracing.PASS_THROUGH,
    });
    new apigateway.LambdaRestApi(this, 'EarlyFlushXrayPassThroughApi', {
      restApiName: `${props.prefix}early-flush-xray-passthrough`,
      handler: passThrough,
      proxy: true,
      deployOptions: { tracingEnabled: true },
      endpointConfiguration: { types: [apigateway.EndpointType.REGIONAL] },
    });

    createMaskingInExtensionLambda(
        this, props, 'node', runtimes[runtimes.length - 1], 'masking_in_extension.handler',
        lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node')),
    );

    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambda.Function(this, `single-traced-${runtimeName}`, {
        functionName: `${props.prefix}single-traced-${runtimeName}`,
        runtime,
        memorySize: 128,
        handler: 'success.handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        code: lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node')),
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
          DASH0_XRAY_TRACES_ENABLED: "true",
        },
        tracing: lambda.Tracing.ACTIVE,
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambdaNodejs.NodejsFunction(this, `cjs-success-${runtimeName}`, {
        functionName: `${props.prefix}cjs-success-${runtimeName}`,
        runtime,
        memorySize: 128,
        entry: path.join(__dirname, '../lambdas/node/check-cjs-bundle.ts'),
        handler: 'handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        bundling: {
          format: lambdaNodejs.OutputFormat.CJS,
        },
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    // Exercise the layer's SDK and extension masking with a customer-bundled OTel API.
    // One supported runtime is sufficient for this extension-owned behavior.
    for (const [mode, rules] of [
      ['disabled', 'false'],
      ['general', 'true'],
      ['custom', '["^customer[.]email$"]'],
    ]) {
      new lambdaNodejs.NodejsFunction(this, `span-masking-${mode}`, {
        functionName: `${props.prefix}span-masking-${mode}`,
        runtime: runtimes[0],
        memorySize: 128,
        entry: path.join(__dirname, '../lambdas/node/span_masking.ts'),
        handler: 'handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
          DASH0_EXTENSION_LOG_LEVEL: 'info',
          DASH0_SEND_ON_INVOCATION_END: 'true',
          DASH0_MASK_RULES: '["^customer[.]credential$"]',
          // The narrow test rules must not expose the function's credentials.
          DASH0_MASK_ENV_VARS: '[".*"]',
          DASH0_MASK_SPAN_ATTRIBUTES: rules,
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    // Custom (user-defined) OpenTelemetry API metrics. Bundled with NodejsFunction because the
    // handler ships its own @opentelemetry/api, as customers do; the layer's copy is bundled into
    // init.mjs and not resolvable from user code.
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambdaNodejs.NodejsFunction(this, `custommetrics-${runtimeName}`, {
        functionName: `${props.prefix}custommetrics-${runtimeName}`,
        runtime,
        memorySize: 128,
        entry: path.join(__dirname, '../lambdas/node/custom_metrics.ts'),
        handler: 'handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
          DASH0_SEND_ON_INVOCATION_END: 'true',
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    // globalThis.configureTracer and configureMeter, defined in a file the function loads with
    // NODE_OPTIONS before the layer's /opt/init.mjs. The bundle is a single file, so the hook file
    // is copied next to it after bundling, where it lands at /var/task/otel-extension.mjs.
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambdaNodejs.NodejsFunction(this, `configure-hooks-${runtimeName}`, {
        functionName: `${props.prefix}configure-hooks-${runtimeName}`,
        runtime,
        memorySize: 128,
        entry: path.join(__dirname, '../lambdas/node/configure_hooks.ts'),
        handler: 'handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        bundling: {
          commandHooks: {
            beforeBundling: () => [],
            beforeInstall: () => [],
            afterBundling: (inputDir: string, outputDir: string) => [
              `cp ${inputDir}/lambdas/node/configure_hooks_extension.mjs ${outputDir}/otel-extension.mjs`,
            ],
          },
        },
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          NODE_OPTIONS: "--import /var/task/otel-extension.mjs",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
          DASH0_SEND_ON_INVOCATION_END: 'true',
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    /*
     * Functions whose handler string carries a directory prefix that the deployment
     * package does not have -- the shape a bundler leaves behind when it flattens its
     * output and nobody updates the handler.
     *
     * The package is a single `index.js` at its root; the handler says `dist/index.handler`.
     * The Lambda runtime still loads it, because when none of `<taskRoot>/dist/index`,
     * `.js`, `.mjs`, `.cjs` exists it falls back to resolving `index` as a *bare*
     * specifier, and NODE_PATH on Lambda contains `/var/task`. The function is therefore
     * perfectly healthy, which is exactly what makes the failure it guards against so
     * hard to spot: `@opentelemetry/instrumentation-aws-lambda` only stats the three
     * extensions, so without `opt/node/lambdaHandlerResolution.mjs` it arms its hook on
     * `/var/task/dist/index`, a path nothing ever loads, and no handler span is produced.
     *
     * `lambda.Function` rather than `NodejsFunction`: the point is to ship the package
     * exactly as written, with no bundling step in between.
     */
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambda.Function(this, `stale-handler-prefix-${runtimeName}`, {
        functionName: `${props.prefix}stale-handler-prefix-${runtimeName}`,
        runtime,
        memorySize: 128,
        handler: 'dist/index.handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        code: lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node-stale-handler-prefix')),
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

    /*
     * An ES module handler that calls `import { request } from 'https'`, as
     * `aws-jwt-verify` does. On nodejs26.x the layer once traced `import https from 'https'`
     * but not this form, so the outgoing request had no client span and no `traceparent`.
     * Shipped unbundled, for the same reason as the stale-handler-prefix functions above.
     */
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambda.Function(this, `named-https-import-${runtimeName}`, {
        functionName: `${props.prefix}named-https-import-${runtimeName}`,
        runtime,
        memorySize: 128,
        handler: 'index.handler',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        code: lambda.Code.fromAsset(path.join(__dirname, '../lambdas/node-named-https-import')),
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }

  }
}

class JavaStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: SubStackProps) {
    super(scope, id, props);

    const javaCode = lambda.Code.fromAsset(path.join(__dirname, '../lambdas/java'), {
      bundling: {
        image: lambda.Runtime.JAVA_17.bundlingImage,
        command: [
          'bash', '-c',
          'chmod +x gradlew && ./gradlew buildZip && cd /asset-output && jar xf /asset-input/build/distributions/lambda-java-1.0-SNAPSHOT.zip',
        ],
      },
    });

    const overrides = {
      handler: 'org.example.HelloHandler::handleRequest',
      code: javaCode,
      memorySize: 512,
      dash0TokenSecretArn: props.dash0TokenSecretArn,
    };
    const runtimes = JAVA_CDK_RUNTIMES;

    createLambdas(this, runtimes, props.layer, props.role, props.logGroup, props.prefix, overrides);

    const latestJava = runtimes[runtimes.length - 1];
    createEarlyFlushLambda(this, props, `early-flush-${latestJava.name.replace(/\./g, '-')}`, latestJava, {
      handler: 'org.example.EarlyFlushHandler::handleRequest', code: javaCode, memorySize: 512,
    });
    createKafkaTriggerLambda(this, props, latestJava, {
      handler: 'org.example.HelloHandler::handleRequest', code: javaCode, memorySize: 512,
    });

    createMaskingInExtensionLambda(
        this, props, 'java', runtimes[runtimes.length - 1],
        'org.example.MaskingInExtensionHandler::handleRequest', javaCode, 512,
    );

    // Custom (user-defined) OpenTelemetry API metrics. Kept as a separate loop instead of a
    // createLambdas scenario to avoid multiplying the function count. OTEL_METRICS_EXPORTER is
    // intentionally not set: the test relies on the layer enabling the OTLP metrics exporter by default.
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      for (const architecture of [lambda.Architecture.X86_64, lambda.Architecture.ARM_64]) {
        const functionName = `${props.prefix}${runtimeName}-custommetrics-${architecture.name}`;
        new lambda.Function(this, functionName, {
          functionName,
          runtime,
          architecture,
          memorySize: 512,
          handler: 'org.example.CustomMetricsHandler::handleRequest',
          timeout: cdk.Duration.seconds(10),
          code: javaCode,
          layers: [props.layer],
          role: props.role,
          environment: {
            AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
            DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
            DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
            DASH0_EXTENSION_LOG_LEVEL: "info",
            DASH0_SEND_ON_INVOCATION_END: 'true',
          },
          logGroup: props.logGroup,
          loggingFormat: lambda.LoggingFormat.TEXT,
        });
      }
    }
  }
}

class ManualStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: SubStackProps) {
    super(scope, id, props);

    const runtimes = NODE_CDK_RUNTIMES;
    const code = lambda.Code.fromAsset(path.join(__dirname, '../lambdas/manual'), {
      bundling: {
        image: lambda.Runtime.NODEJS_24_X.bundlingImage,
        command: [
          'bash', '-c',
          'npm ci --cache /tmp/.npm && cp -au . /asset-output'
        ],
      },
    });
    for (const runtime of runtimes) {
      const runtimeName = runtime.name.replace(/\./g, '-');
      new lambda.Function(this, `manual-instrumentation-${runtimeName}`, {
        functionName: `${props.prefix}manual-instrumentation-${runtimeName}`,
        runtime,
        memorySize: 512,
        handler: 'index.hello',
        architecture: lambda.Architecture.X86_64,
        timeout: cdk.Duration.seconds(10),
        code,
        layers: [props.layer],
        role: props.role,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: "/opt/wrapper",
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }
  }
}

const GO_BUILD_COMMAND = 'CGO_ENABLED=0 go build -trimpath -tags lambda.norpc -o';

function createGoCode(sourceDir: string, architecture: lambda.Architecture, webAdapter = false): lambda.Code {
  const goArch = architecture === lambda.Architecture.ARM_64 ? 'arm64' : 'amd64';
  const binary = webAdapter ? 'server' : 'bootstrap';
  const target = webAdapter ? './web-adapter' : '.';
  return lambda.Code.fromAsset(sourceDir, {
    assetHashType: cdk.AssetHashType.OUTPUT,
    bundling: {
      image: cdk.DockerImage.fromRegistry('public.ecr.aws/docker/library/golang:1.26'),
      environment: { GOOS: 'linux', GOARCH: goArch, GOCACHE: '/tmp/go-cache', GOPATH: '/tmp/go' },
      command: ['bash', '-c', `${GO_BUILD_COMMAND} /asset-output/${binary} ${target}`],
      local: {
        tryBundle(outputDir: string) {
          try {
            execSync('go version', { stdio: 'ignore' });
          } catch {
            return false;
          }
          execSync(`${GO_BUILD_COMMAND} "${path.join(outputDir, binary)}" ${target}`, {
            cwd: sourceDir,
            env: { ...process.env, GOOS: 'linux', GOARCH: goArch },
            stdio: 'inherit',
          });
          return true;
        },
      },
    },
  });
}

class GoManualStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: SubStackProps) {
    super(scope, id, props);

    const sourceDir = path.join(__dirname, '../lambdas/go-manual');
    for (const architecture of [lambda.Architecture.X86_64, lambda.Architecture.ARM_64]) {
      const functionName = `${props.prefix}go-manual-instrumentation-${architecture.name}`;
      new lambda.Function(this, functionName, {
        functionName,
        runtime: lambda.Runtime.PROVIDED_AL2023,
        architecture,
        memorySize: 512,
        handler: 'bootstrap',
        timeout: cdk.Duration.seconds(10),
        code: createGoCode(sourceDir, architecture),
        layers: [props.layer],
        role: props.role,
        environment: {
          DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
          DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
          DASH0_EXTENSION_LOG_LEVEL: "info",
        },
        logGroup: props.logGroup,
        loggingFormat: lambda.LoggingFormat.TEXT,
      });
    }
  }
}

interface DockerizedStackProps extends cdk.NestedStackProps {
  role: iam.Role;
  logGroup: logs.ILogGroup;
  prefix: string;
}

class DockerizedStack extends cdk.NestedStack {
  constructor(scope: Construct, id: string, props: DockerizedStackProps) {
    super(scope, id, props);

    const account = process.env.CDK_DEFAULT_ACCOUNT;
    const region = process.env.CDK_DEFAULT_REGION;

    for (const runtime of ["python", "node", "java"]) {
      for (const architecture of [lambda.Architecture.X86_64, lambda.Architecture.ARM_64]) {
        const extensionImage = `${account}.dkr.ecr.${region}.amazonaws.com/${props.prefix}dash0-extension-${runtime}:latest`;
        const platform = architecture === lambda.Architecture.ARM_64
          ? ecr_assets.Platform.LINUX_ARM64
          : ecr_assets.Platform.LINUX_AMD64;
        new lambda.DockerImageFunction(this, `dockerized-${runtime}-${architecture.name}`, {
          functionName: `${props.prefix}dockerized-${runtime}-${architecture.name}`,
          code: lambda.DockerImageCode.fromImageAsset(path.join(__dirname, `../lambdas/dockerized-${runtime}`), {
            buildArgs: {
              EXTENSION_IMAGE: extensionImage,
            },
            extraHash: Date.now().toString(),
            platform,
          }),
          memorySize: 512,
          architecture,
          timeout: cdk.Duration.seconds(10),
          role: props.role,
          environment: {
            DASH0_TOKEN: process.env.DASH0_DEV_API_TOKEN!,
            DASH0_ENDPOINT: "https://ingress.eu-west-1.aws.dash0-dev.com:4318",
            DASH0_EXTENSION_LOG_LEVEL: "info",
          },
          logGroup: props.logGroup,
          loggingFormat: lambda.LoggingFormat.TEXT,
        });
      }
    }
  }
}

export class IntegrationTestsStack extends cdk.Stack {
  constructor(scope: Construct, id: string, props?: cdk.StackProps) {
    super(scope, id, props);

    const prefix = process.env.RESOURCE_PREFIX ?? '';

    const pythonLayer = getLatestLayerVersion(this, 'pythonLrapLayer', `${prefix}dash0-extension-python`);
    const nodeLayer = getLatestLayerVersion(this, 'nodeLrapLayer', `${prefix}dash0-extension-node`);
    const javaLayer = getLatestLayerVersion(this, 'javaLrapLayer', `${prefix}dash0-extension-java`);
    const manualLayer = getLatestLayerVersion(this, 'manualLrapLayer', `${prefix}dash0-extension-manual`);
    const role = new iam.Role(this, 'IntegrationTestsLambdaRole', {
      assumedBy: new iam.ServicePrincipal('lambda.amazonaws.com'),
      managedPolicies: [
        iam.ManagedPolicy.fromAwsManagedPolicyName('service-role/AWSLambdaBasicExecutionRole'),
      ],
    });

    const sharedLogGroup = new logs.LogGroup(this, 'IntegrationTestsLogGroup', {
      removalPolicy: cdk.RemovalPolicy.DESTROY,
      retention: logs.RetentionDays.ONE_DAY,
    });

    const dash0TokenSecret = new secretsmanager.Secret(this, 'Dash0TokenSecret', {
      secretName: `${prefix}dash0-token-secret`,
      secretStringValue: cdk.SecretValue.unsafePlainText(process.env.DASH0_DEV_API_TOKEN!),
      removalPolicy: cdk.RemovalPolicy.DESTROY,
    });
    dash0TokenSecret.grantRead(role);

    const adapter = lambda.LayerVersion.fromLayerVersionArn(this, 'WebAdapter',
      `arn:aws:lambda:${this.region}:753240598075:layer:LambdaAdapterLayerX86:29`);
    const webDir = path.join(__dirname, '../lambdas/web-adapter');
    const architecture = lambda.Architecture.X86_64;
    for (const [language, runtime, layer, code] of [
      ['node', lambda.Runtime.NODEJS_22_X, nodeLayer, lambda.Code.fromAsset(path.join(webDir, 'node'))],
      ['python', lambda.Runtime.PYTHON_3_12, pythonLayer, lambda.Code.fromAsset(path.join(webDir, 'python'), {
        bundling: {
          image: lambda.Runtime.PYTHON_3_12.bundlingImage,
          command: ['bash', '-c', 'pip install -r requirements.txt -t /asset-output && cp server.py run.sh /asset-output/'],
        },
      })],
      ['java', lambda.Runtime.JAVA_21, javaLayer, lambda.Code.fromAsset(path.join(webDir, 'java'), {
        bundling: {
          image: lambda.Runtime.JAVA_21.bundlingImage,
          command: ['bash', '-c', 'javac -d /asset-output Server.java && cp run.sh /asset-output/'],
        },
      })],
      // A managed runtime runs /opt/wrapper. On provided.al2023 the function's
      // bootstrap would bypass both the wrapper and the adapter bootstrap.
      ['go', lambda.Runtime.NODEJS_22_X, manualLayer,
        createGoCode(path.join(__dirname, '../lambdas/go-manual'), architecture, true)],
    ] as const) {
      const functionName = `${prefix}web-adapter-${language}`;
      new lambda.Function(this, functionName, {
        functionName, runtime, architecture, code, role,
        handler: language === 'go' ? 'server' : 'run.sh',
        memorySize: 2048,
        timeout: cdk.Duration.seconds(30),
        layers: [adapter, layer],
        logGroup: sharedLogGroup,
        environment: {
          AWS_LAMBDA_EXEC_WRAPPER: '/opt/wrapper',
          AWS_LWA_LAMBDA_RUNTIME_API_PROXY: '127.0.0.1:9009',
          AWS_LWA_READINESS_CHECK_PROTOCOL: 'tcp',
          DASH0_TOKEN_SECRET_ARN: dash0TokenSecret.secretArn,
          DASH0_DATASET: 'lambda-extension-tests',
          DASH0_ENDPOINT: 'https://ingress.eu-west-1.aws.dash0-dev.com:4318',
        },
      });
    }

    new PythonStack(this, 'PythonStack', {
      role,
      layer: pythonLayer,
      logGroup: sharedLogGroup,
      prefix,
      dash0TokenSecretArn: dash0TokenSecret.secretArn,
    });

    new NodeStack(this, 'NodeStack', {
      role,
      layer: nodeLayer,
      logGroup: sharedLogGroup,
      prefix,
      dash0TokenSecretArn: dash0TokenSecret.secretArn,
    });

    new JavaStack(this, 'JavaStack', {
      role,
      layer: javaLayer,
      logGroup: sharedLogGroup,
      prefix,
      dash0TokenSecretArn: dash0TokenSecret.secretArn,
    });

    new ManualStack(this, 'ManualStack', {
      role,
      layer: manualLayer,
      logGroup: sharedLogGroup,
      prefix,
    });

    new GoManualStack(this, 'GoManualStack', {
      role,
      layer: manualLayer,
      logGroup: sharedLogGroup,
      prefix,
    });

    new DockerizedStack(this, 'DockerizedStack', {
      role,
      logGroup: sharedLogGroup,
      prefix,
    });

    new PythonTracingScenariosStack(this, 'TracingScenariosStack', {
      layer: pythonLayer,
      logGroup: sharedLogGroup,
      prefix,
    });

    new NodeTracingScenariosStack(this, 'NodeTracingScenariosStack', {
      layer: nodeLayer,
      logGroup: sharedLogGroup,
      prefix,
    });

    new JavaTracingScenariosStack(this, 'JavaTracingScenariosStack', {
      layer: javaLayer,
      logGroup: sharedLogGroup,
      prefix,
    });

    new DbTestingStack(this, 'DbTestingStack', {
      nodeLayer,
      pythonLayer,
      logGroup: sharedLogGroup,
      prefix,
    });
  }
}
