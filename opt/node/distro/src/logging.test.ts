import { diag } from '@opentelemetry/api';
import { logger } from './logging';

describe('diag logger', () => {
  const originalWarn = console.warn;
  afterEach(() => {
    console.warn = originalWarn;
  });

  // The Lambda runtime replaces `console` after the distro is loaded; SDK messages must go through
  // the replacement to get its timestamp, request id and level.
  it('writes through the console methods in place at call time', () => {
    const patchedWarn = jest.fn();
    console.warn = patchedWarn;

    diag.warn('from the SDK');
    logger.warn('from the distro');

    expect(patchedWarn.mock.calls).toEqual([['from the SDK'], ['@dash0/opentelemetry', 'from the distro']]);
  });
});
