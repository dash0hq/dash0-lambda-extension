import { diag, DiagLogLevel, type DiagLogger } from '@opentelemetry/api';
import { DASH0_LOGGING_NAMESPACE } from './constants';

declare global {
  // eslint-disable-next-line @typescript-eslint/no-namespace
  namespace NodeJS {
    interface ProcessEnv {
      DASH0_DEBUG?: string;
    }
  }
}

export const logger = diag.createComponentLogger({
  namespace: DASH0_LOGGING_NAMESPACE,
});

/*
 * Unlike the upstream `DiagConsoleLogger`, which keeps the `console` methods from when it was
 * loaded, this looks them up on every call. Once the Lambda runtime has patched `console`, SDK
 * messages are written like the function's own logs, with a timestamp, request id and level that
 * the extension parses. Messages logged before that, while `/opt/init.mjs` runs, stay unformatted.
 */
const lambdaConsoleLogger: DiagLogger = {
  error: (...args) => console.error(...args),
  warn: (...args) => console.warn(...args),
  info: (...args) => console.info(...args),
  debug: (...args) => console.debug(...args),
  verbose: (...args) => console.trace(...args),
};

diag.setLogger(lambdaConsoleLogger, {
  logLevel:
    process.env.DASH0_DEBUG?.toLowerCase() === 'true' ? DiagLogLevel.DEBUG : DiagLogLevel.INFO,
  suppressOverrideMessage: true, // Suppress noise in logs
});
