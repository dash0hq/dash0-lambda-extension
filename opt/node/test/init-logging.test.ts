/*
 * The distro must not log on every cold start. `init.mjs` runs before the Lambda runtime patches
 * `console`, so whatever it logs reaches the extension without a level and is exported with an
 * unknown severity. The deployment package below has no `package.json`, like most bundled ones,
 * which made upstream log "Failed extracting version /var/task" when the handler loaded.
 */

import { spawnSync } from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const ROOT = path.join(__dirname, '..');
const RUNNER = path.join(__dirname, 'custom-metrics', 'runner.mjs');

let taskRoot: string;

beforeAll(() => {
  // `init.mjs` imports the compiled distro; CI runs `npm test` without `npm run build`.
  spawnSync(
    process.execPath,
    [require.resolve('typescript/bin/tsc'), '-p', 'distro/tsconfig.json', '--skipLibCheck'],
    { cwd: ROOT, stdio: 'inherit' }
  );
  taskRoot = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'lambda-task-root-')));
  fs.writeFileSync(path.join(taskRoot, 'index.js'), 'exports.handler = async () => ({ statusCode: 200 });');
}, 120_000);

afterAll(() => {
  fs.rmSync(taskRoot, { recursive: true, force: true });
});

it('starts and wraps the handler without logging anything', () => {
  const run = spawnSync(
    process.execPath,
    [RUNNER, JSON.stringify({ taskRoot, handler: 'index.handler' })],
    { encoding: 'utf8' }
  );
  const resultLine = run.stdout.split('\n').find(l => l.startsWith('RESULT '));
  const result = JSON.parse(resultLine!.slice('RESULT '.length));

  // The handler span reaching the extension shows the handler was still wrapped.
  expect(result.atHandlerExit.map((r: { path: string }) => r.path)).toContain('/v1/traces');
  expect(run.stdout.replace(resultLine!, '').trim()).toBe('');
  expect(run.stderr).toBe('');
});

it('starts and wraps a CJS handler cleanly with DASH0_DISABLE_ESM_HOOK=true and OTEL_NODE_ENABLED_INSTRUMENTATIONS=none', () => {
  const run = spawnSync(
    process.execPath,
    [RUNNER, JSON.stringify({ taskRoot, handler: 'index.handler' })],
    {
      encoding: 'utf8',
      env: {
        ...process.env,
        DASH0_DISABLE_ESM_HOOK: 'true',
        OTEL_NODE_ENABLED_INSTRUMENTATIONS: 'none',
      },
    }
  );
  const resultLine = run.stdout.split('\n').find(l => l.startsWith('RESULT '));
  const result = JSON.parse(resultLine!.slice('RESULT '.length));

  expect(result.atHandlerExit.map((r: { path: string }) => r.path)).toContain('/v1/traces');
  expect(run.stdout.replace(resultLine!, '').trim()).toBe('');
  expect(run.stderr).toBe('');
});
