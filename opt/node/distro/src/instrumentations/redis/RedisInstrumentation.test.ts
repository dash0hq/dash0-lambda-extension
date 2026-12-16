import Dash0RedisInstrumentation from './RedisInstrumentation';

const serializer = () => {
  const serialize = new Dash0RedisInstrumentation().getInstrumentation().getConfig()
    .dbStatementSerializer;
  if (!serialize) throw new Error('no dbStatementSerializer configured');
  return serialize as (cmdName: unknown, cmdArgs: unknown) => string;
};

describe('Dash0RedisInstrumentation dbStatementSerializer', () => {
  test('writes the command with its arguments', () => {
    // payloadStringify JSON-encodes the statement string.
    expect(serializer()('SET', ['user:1', 'jane@example.com'])).toBe(
      '"SET user:1 jane@example.com"'
    );
  });

  /*
   * The redis v2/v3 path of @opentelemetry/instrumentation-redis does not catch serializer
   * errors, so throwing here would fail the customer's Redis command.
   */
  test.each([
    ['a Symbol argument', ['key', Symbol('value')]],
    ['an argument whose toString throws', ['key', { toString: () => { throw new Error('boom'); } }]],
    ['arguments that are not iterable', undefined],
    ['arguments that are null', null],
  ])('falls back to the command name for %s', (_name, cmdArgs) => {
    expect(serializer()('GET', cmdArgs)).toBe('GET');
  });
});
