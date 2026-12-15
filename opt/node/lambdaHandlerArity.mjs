/*
 * On Node.js <= 22, upstream wraps every handler in a three-parameter function. The
 * nodejs22.x runtime warns about callback handlers when the function it loads has
 * `length == 3` and is not async, so every cold start logged the warning (issue #177).
 * Give handlers that declare no callback a two-parameter wrapper. It still passes every
 * argument on, for handlers that read the callback without declaring it (`...args`).
 */

const HANDLER_STREAMING = Symbol.for('aws.lambda.runtime.handler.streaming');

// The nodejs24.x runtime's rule for callback handlers.
export function handlerTakesCallback(handler) {
  return typeof handler === 'function' && handler.length >= 3;
}

export function chooseHandlerWrapperByArity(instrumentation) {
  const getPatchHandler = instrumentation._getPatchHandler;
  if (typeof getPatchHandler !== 'function') {
    return instrumentation;
  }

  instrumentation._getPatchHandler = function (original) {
    const patched = getPatchHandler.apply(this, arguments);

    if (
      typeof patched !== 'function' ||
      patched.length < 3 ||
      handlerTakesCallback(original) ||
      // The streaming wrapper's third parameter is `context`, not a callback.
      original?.[HANDLER_STREAMING]
    ) {
      return patched;
    }

    return function patchedHandlerWithoutCallback(event, context) {
      return patched.apply(this, arguments);
    };
  };

  return instrumentation;
}
