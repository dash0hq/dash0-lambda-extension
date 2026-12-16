/*
 * Regression test for a customer report: on nodejs26.x, an ES module handler bundle that
 * called `import { request } from "https"` (aws-jwt-verify does) produced no client span,
 * while `import https from "https"` was traced, and nodejs24.x traced both.
 *
 * The webpack bundle of `init.mjs` imports `node:http` and `node:https` statically, so Node
 * has built their ES module namespaces before the http instrumentation patches the
 * CommonJS exports. On Node 26 nothing copied the patched functions back into the
 * namespaces, and named imports kept the originals. `init.mjs` now calls
 * `syncBuiltinESMExports()` there.
 *
 * It needs the shipped artifact: the source `init.mjs` does not import the built-ins
 * statically, and does not show the bug. So this bundles it with the real
 * `webpack.config.mjs` and runs the result with `node --import`, in child processes:
 * require-in-the-middle and import-in-the-middle cannot patch inside jest's module loader.
 */

import { execFileSync } from 'child_process';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

const NODE_DIR = path.resolve(__dirname, '..');

const BUNDLE_SCRIPT = `
import webpack from 'webpack';
import config from './webpack.config.mjs';
const outDir = process.argv[1];
const stats = await new Promise((resolve, reject) =>
  webpack({ ...config, output: { ...config.output, path: outDir } }, (err, s) =>
    err ? reject(err) : resolve(s)));
if (stats.hasErrors()) {
  console.error(stats.toString('errors-only'));
  process.exit(1);
}
`;

// Each handler sends one request to a port nothing listens on. The request fails, which
// still ends a client span. `localhost` because the distro ignores 127.0.0.1, the
// extension's own address.
const handlers: Record<string, string> = {
  'import { request } from "https"': 'request',
  'import { request } from "node:https"': 'request',
  'import { get } from "http"': 'get',
  'import https from "https"': 'https.request',
  'import * as https from "https"': 'https.request',
};

describe('outgoing requests from the bundled init.mjs', () => {
  let workDir: string;
  let bundle: string;

  beforeAll(() => {
    // init.mjs imports the compiled distro, and CI runs `npm test` without `npm run build`.
    execFileSync(process.execPath, [require.resolve('typescript/bin/tsc'), '-p', 'distro/tsconfig.json', '--skipLibCheck'], {
      cwd: NODE_DIR,
      stdio: ['ignore', 'inherit', 'inherit'],
    });
    workDir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'named-builtin-')));
    execFileSync(process.execPath, ['--input-type=module', '-e', BUNDLE_SCRIPT, path.join(workDir, 'dist')], {
      cwd: NODE_DIR,
      stdio: ['ignore', 'ignore', 'inherit'],
    });
    bundle = path.join(workDir, 'dist', 'init.mjs');
    // The bundle loads import-in-the-middle and require-in-the-middle from node_modules, the
    // way it finds them in /opt/node_modules on Lambda.
    fs.symlinkSync(path.join(NODE_DIR, 'node_modules'), path.join(workDir, 'node_modules'));
  }, 180_000);

  afterAll(() => {
    fs.rmSync(workDir, { recursive: true, force: true });
  });

  it.each(Object.entries(handlers))('traces %s', (statement, call) => {
    const handler = path.join(workDir, 'handler.mjs');
    const spanFile = path.join(workDir, 'spans.jsonl');
    fs.writeFileSync(handler, `
      ${statement};
      const req = ${call}({ host: 'localhost', port: 1 });
      console.log(req.getHeader('traceparent'));
      await new Promise(resolve => {
        req.on('error', resolve);
        if (!req.writableEnded) req.end();
      });
    `);
    fs.rmSync(spanFile, { force: true });

    const stdout = execFileSync(process.execPath, ['--import', bundle, handler], {
      cwd: workDir,
      encoding: 'utf8',
      stdio: ['ignore', 'pipe', 'inherit'],
      timeout: 60_000,
      env: { ...process.env, DASH0_DEBUG_SPANDUMP: spanFile, DASH0_TOKEN: 'test', OTEL_SERVICE_NAME: 'named-builtin-imports' },
    });

    const spans = fs.readFileSync(spanFile, 'utf8').split('\n').filter(Boolean).map((line) => JSON.parse(line));
    // SpanKind.CLIENT
    const clients = spans.filter((span) => span.kind === 2);
    expect(clients).toHaveLength(1);
    expect(stdout.split('\n')).toContain(`00-${clients[0].traceId}-${clients[0].id}-01`);
  }, 90_000);
});
