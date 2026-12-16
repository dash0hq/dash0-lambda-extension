import { CommonUtils, ScrubContext } from '@lumigo/node-core';
import type { Span } from '@opentelemetry/api';
import { RedisInstrumentation } from '@opentelemetry/instrumentation-redis';
import { getSpanAttributeMaxLength } from '../../utils';
import { TracingInstrumentor } from '../instrumentor';

/*
 * The redis v2/v3 path of @opentelemetry/instrumentation-redis calls the serializer without a
 * try/catch, so an exception here would fail the customer's Redis command. Fall back to the
 * command name instead.
 */
export function serializeRedisStatement(cmdName: string, cmdArgs: Array<string | Buffer>): string {
  try {
    const statement = [cmdName, ...cmdArgs].join(' ');
    return CommonUtils.payloadStringify(
      statement,
      ScrubContext.HTTP_REQUEST_BODY,
      getSpanAttributeMaxLength()
    );
  } catch {
    return typeof cmdName === 'string' ? cmdName : '';
  }
}

export default class Dash0RedisInstrumentation extends TracingInstrumentor<RedisInstrumentation> {
  override isApplicable(): boolean {
    return (
      super.isApplicable()
    );
  }

  getInstrumentedModules(): string[] {
    return ['redis'];
  }

  getInstrumentation(): RedisInstrumentation {
    return new RedisInstrumentation({
      dbStatementSerializer: serializeRedisStatement,
      responseHook: (
        span: Span,
        cmdName: string,
        cmdArgs: (string | Buffer)[],
        response: unknown
      ) => {
        span.setAttribute(
          `db.response.body`,
          CommonUtils.payloadStringify(
            response,
            ScrubContext.HTTP_RESPONSE_BODY,
            getSpanAttributeMaxLength()
          )
        );
      },
    });
  }
}
