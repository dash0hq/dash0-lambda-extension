import { metrics } from '@opentelemetry/api';
import { OTLPMetricExporter } from '@opentelemetry/exporter-metrics-otlp-http';
import { OTLPTraceExporter } from '@opentelemetry/exporter-trace-otlp-http';
import { registerInstrumentations } from '@opentelemetry/instrumentation';
import type { Resource } from '@opentelemetry/resources';
import {
  detectResources,
  envDetector,
  processDetector,
  resourceFromAttributes,
  defaultResource,
} from '@opentelemetry/resources';
import {BasicTracerProvider, BatchSpanProcessor, SimpleSpanProcessor} from '@opentelemetry/sdk-trace-base';
import { NodeTracerProvider, type NodeTracerConfig } from '@opentelemetry/sdk-trace-node';
import { MeterProvider, type MeterProviderOptions, PeriodicExportingMetricReader } from '@opentelemetry/sdk-metrics';

import {
  DEFAULT_DASH0_EXTENSION_ENDPOINT,
} from './constants';
import { FileSpanExporter } from './exporters';

import Dash0GrpcInstrumentation from './instrumentations/@grpc/grpc-js/GrpcInstrumentation';
import Dash0NestInstrumentation from './instrumentations/@nestjs/core/NestInstrumentation';
import Dash0AmqplibInstrumentation from './instrumentations/amqplib/AmqplibInstrumentation';
import Dash0AwsLambdaInstrumentation from './instrumentations/aws-lambda/AwsLambdaInstrumentation';
import Dash0ExpressInstrumentation from './instrumentations/express/ExpressInstrumentation';
import Dash0FastifyInstrumentation from './instrumentations/fastify/FastifyInstrumentation';
import Dash0HttpInstrumentation from './instrumentations/https/HttpInstrumentation';
import Dash0IORedisInstrumentation from './instrumentations/ioredis/IORedisInstrumentation';
import Dash0KafkaJsInstrumentation from './instrumentations/kafkajs/KafkaJsInstrumentation';
import Dash0MongoDBInstrumentation from './instrumentations/mongodb/MongoDBInstrumentation';
import Dash0Mysql2Instrumentation from './instrumentations/mysql2/Mysql2Instrumentation';
import Dash0PgInstrumentation from './instrumentations/pg/PgInstrumentation';
import Dash0PrismaInstrumentation from './instrumentations/prisma/PrismaInstrumentation';
import Dash0RedisInstrumentation from './instrumentations/redis/RedisInstrumentation';
import Dash0UndiciInstrumentation from "./instrumentations/undici/UndiciInstrumentation";
import { Dash0AwsSdkV3LibInstrumentation } from './instrumentations/aws-sdk';

import { CompositePropagator, W3CBaggagePropagator } from '@opentelemetry/core';
import { Dash0W3CTraceContextPropagator } from './propagator/w3cTraceContextPropagator';
import { getSpanAttributeMaxLength } from './utils';
import { safeRequire } from './requireUtils';
import { AWSXRayLambdaPropagator } from '@opentelemetry/propagator-aws-xray-lambda';

declare global {
  /*
   * Same names and signatures as the upstream OpenTelemetry Lambda layer's hooks: functions the
   * application assigns to `globalThis` in a module loaded before `/opt/init.mjs` (for example with
   * `NODE_OPTIONS=--import /var/task/otel-extension.mjs`). Each receives the provider config the
   * distro would use, including the processors and readers that export to the extension, and
   * returns the keys to change, such as extra span processors or metric views.
   */
  function configureTracer(defaultConfig: NodeTracerConfig): NodeTracerConfig;
  function configureMeter(defaultConfig: MeterProviderOptions): MeterProviderOptions;

  // eslint-disable-next-line @typescript-eslint/no-namespace
  namespace NodeJS {
    interface ProcessEnv {
      DASH0_DEBUG?: string;
      DASH0_DEBUG_SPANDUMP?: string;
      DASH0_EXTENSION_ENDPOINT?: string;
      DASH0_SWITCH_OFF?: string;
      DASH0_TOKEN?: string;
    }
  }
}

export interface Dash0SdkInitialization {
  readonly tracerProvider: BasicTracerProvider;
  readonly meterProvider: MeterProvider;
  readonly resource: Resource;
  readonly instrumentedModules: string[];
}

import { dirname, join } from 'path';
import { logger } from './logging';

const traceEndpoint = process.env.DASH0_EXTENSION_ENDPOINT || DEFAULT_DASH0_EXTENSION_ENDPOINT;
const metricsEndpoint = new URL('/v1/metrics', traceEndpoint).toString();

let isTraceInitialized = false;

/*
 * Like upstream, the keys the hook returns replace the defaults one by one, so a partial return such
 * as `{ spanProcessors }` keeps the other defaults. A hook that forgets to return, or is `async`,
 * would otherwise build a provider without exporters and drop all telemetry without a log line.
 */
function applyConfigHook<T extends object>(name: string, hook: (defaultConfig: T) => T, defaultConfig: T): T {
  const config: unknown = hook(defaultConfig);
  if (typeof config !== 'object' || config === null || typeof (config as PromiseLike<T>).then === 'function') {
    logger.error(
      `globalThis.${name} must synchronously return a config object; ignoring its return value and using the default config.`
    );
    return defaultConfig;
  }
  return { ...defaultConfig, ...config };
}

function reportInitError(err: Error) {
  logger.error(
    'An error occurred while initializing the Dash0 OpenTelemetry Distro: no telemetry will be collected and sent.',
    err
  );
}

export const init = async (): Promise<Dash0SdkInitialization> => {
  if (isTraceInitialized) {
    const message =
      'The Dash0 OpenTelemetry Distro is already initialized: additional attempt to initialize has been ignored.';
    logger.debug(message);

    throw new Error(message);
  }

  isTraceInitialized = true;

  try {
    if (process.env.DASH0_SWITCH_OFF?.toLowerCase() === 'true') {
      logger.info(
        'The Dash0 OpenTelemetry Distro is switched off (the "DASH0_SWITCH_OFF" environment variable is set): no telemetry will be sent to Dash0.'
      );
      return;
    }

    const { version: distroVersion } =
      safeRequire(join(dirname(__dirname), 'package.json')) ||
      safeRequire(join(__dirname, 'package.json')) ||
      {};

    const ignoredHostnames = [new URL(traceEndpoint).hostname];

    const lambdaInstrumentation = new Dash0AwsLambdaInstrumentation();

    const instrumentationsToInstall = [
      new Dash0AmqplibInstrumentation(),
      lambdaInstrumentation,
      new Dash0ExpressInstrumentation(),
      new Dash0GrpcInstrumentation(),
      new Dash0NestInstrumentation(),
      new Dash0FastifyInstrumentation(),
      new Dash0HttpInstrumentation(...ignoredHostnames),
      new Dash0IORedisInstrumentation(),
      new Dash0KafkaJsInstrumentation(),
      new Dash0MongoDBInstrumentation(),
      new Dash0Mysql2Instrumentation(),
      new Dash0PgInstrumentation(),
      new Dash0PrismaInstrumentation(),
      new Dash0RedisInstrumentation(),
      new Dash0AwsSdkV3LibInstrumentation(),
      new Dash0UndiciInstrumentation(),
    ].filter((i) => i.isApplicable());

    /*
     * Register instrumentation globally, so that all tracer providers
     * will receive traces. This may be necessary when there is already
     * built-in instrumentation in the app.
     */
    registerInstrumentations({
      instrumentations: instrumentationsToInstall.map((i) => i.getInstrumentation()),
    });

    const instrumentedModules: string[] = instrumentationsToInstall.flatMap((i) =>
      i.getInstrumentedModules()
    );

    logger.debug(`Instrumented modules: ${instrumentedModules.join(', ')}`);

    const dashToken = process.env.DASH0_TOKEN || '';

    const infrastructureDetectors = [
      envDetector,
      processDetector,
    ];

    /*
     * These are the resources describing the infrastructure and the runtime that will be
     * sent along with the dependency reporting.
     */
    const infrastructureResource = defaultResource().merge(
      detectResources({
        detectors: infrastructureDetectors,
      })
    );

    const resource = defaultResource()
      .merge(infrastructureResource)

    // Build span processors array
    const spanProcessors = [];
    if (process.env.DASH0_DEBUG_SPANDUMP) {
      spanProcessors.push(
        new SimpleSpanProcessor(new FileSpanExporter(process.env.DASH0_DEBUG_SPANDUMP))
      );
    }

    const otlpTraceExporter = new OTLPTraceExporter({
      url: traceEndpoint,
      headers: {
        Authorization: `Bearer ${dashToken.trim()}`,
      },
    });

    spanProcessors.push(
      new BatchSpanProcessor(otlpTraceExporter, {
        // The maximum queue size. After the size is reached spans are dropped.
        maxQueueSize: 1000,
        // The maximum batch size of every export. It must be smaller or equal to maxQueueSize.
        maxExportBatchSize: 100,
      })
    );

    let tracerConfig: NodeTracerConfig = {
      resource,
      spanLimits: {
        attributeValueLengthLimit: getSpanAttributeMaxLength(),
      },
      spanProcessors,
    };
    if (typeof configureTracer === 'function') {
      tracerConfig = applyConfigHook('configureTracer', configureTracer, tracerConfig);
    }

    const tracerProvider = new NodeTracerProvider(tracerConfig);

    tracerProvider.register({
      propagator: new CompositePropagator({
        propagators: [
          new Dash0W3CTraceContextPropagator(),
          new W3CBaggagePropagator(),
          new AWSXRayLambdaPropagator(),
        ],
      }),
    });

    /*
     * Registered after the library instrumentations above, which take their meter when they
     * are created: only metrics recorded by the application reach this provider. The
     * aws-lambda instrumentation force-flushes it at handler exit (see `bindProviders`), so the
     * periodic export is only a fallback.
     */
    let meterConfig: MeterProviderOptions = {
      resource,
      readers: [
        new PeriodicExportingMetricReader({
          exporter: new OTLPMetricExporter({
            url: metricsEndpoint,
            headers: {
              Authorization: `Bearer ${dashToken.trim()}`,
            },
          }),
          exportIntervalMillis: 60_000,
        }),
      ],
    };
    if (typeof configureMeter === 'function') {
      meterConfig = applyConfigHook('configureMeter', configureMeter, meterConfig);
    }

    const meterProvider = new MeterProvider(meterConfig);
    metrics.setGlobalMeterProvider(meterProvider);

    // Must follow the providers' creation: see the method for why the Lambda
    // instrumentation needs the providers themselves, not only the global ones.
    lambdaInstrumentation.bindProviders(tracerProvider, meterProvider);

    /*
     * Debug, not info: `init.mjs` runs before the Lambda runtime patches `console`, so this line
     * reaches the logs raw, without a timestamp or level, and would be exported on every cold
     * start with an unknown severity.
     */
    logger.debug(
      `Dash0 OpenTelemetry Distro started`
    );

    return {
      tracerProvider,
      meterProvider,
      resource,
      instrumentedModules,
    };
  } catch (err) {
    reportInitError(err);
    throw err;
  }
};
