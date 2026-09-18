/*
 * On Node.js <= 22, upstream wraps every handler in a three-parameter function. The
 * nodejs22.x runtime warns about callback handlers when the function it loads has
 * `length == 3` and is not async, so every cold start logged the warning (issue #177).
 * Give handlers that declare no callback a two-parameter wrapper. It still passes every
 * argument on, for handlers that read the callback without declaring it (`...args`).
 */

const HANDLER_STREAMING = Symbol.for('aws.lambda.runtime.handler.streaming');

// The nodejs24.x runtime's rule for callback handlers.
export function handlerTakesCallback(handler: unknown): boolean {
  return typeof handler === 'function' && handler.length >= 3;
}

/**
 * `_getPatchHandler` is `private` in the upstream type declarations, so it is reached
 * through this structural type rather than the class.
 */
type PatchHandlerHost = { _getPatchHandler?: (original: any, ...rest: any[]) => any };

export function chooseHandlerWrapperByArity<T>(instrumentation: T): T {
  const host = instrumentation as unknown as PatchHandlerHost;
  const getPatchHandler = host._getPatchHandler;
  if (typeof getPatchHandler !== 'function') {
    return instrumentation;
  }

  host._getPatchHandler = function (this: unknown, original: any, ...rest: any[]) {
    const patched = getPatchHandler.call(this, original, ...rest);

    if (
      typeof patched !== 'function' ||
      patched.length < 3 ||
      handlerTakesCallback(original) ||
      // The streaming wrapper's third parameter is `context`, not a callback.
      original?.[HANDLER_STREAMING]
    ) {
      return patched;
    }

    // eslint-disable-next-line @typescript-eslint/no-unused-vars
    return function patchedHandlerWithoutCallback(this: unknown, event: unknown, context: unknown) {
      // eslint-disable-next-line prefer-rest-params
      return patched.apply(this, arguments);
    };
  };

  return instrumentation;
}
