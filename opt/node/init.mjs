import * as dash0 from "./distro/dist/src/distro.js";
import {AwsLambdaInstrumentation} from '@opentelemetry/instrumentation-aws-lambda';
import {registerInstrumentations} from '@opentelemetry/instrumentation';
import {createRequire, register, syncBuiltinESMExports} from "module";
import {resolveLambdaHandler} from "./lambdaHandlerResolution.mjs";
import {chooseHandlerWrapperByArity} from "./lambdaHandlerArity.mjs";

function registerLambdaHandler(tracerProvider, meterProvider) {

// When esbuild bundles ESM to CJS format, it defines exports using non-configurable
// accessor descriptors. OpenTelemetry's shimmer then fails with "Cannot redefine property"
// when trying to wrap the handler. This replaces such exports with a new object that has
// configurable data descriptors so shimmer can wrap them.
// See: https://github.com/evanw/esbuild/issues/2199
    function makeExportsConfigurable(moduleExports) {
        if (typeof moduleExports !== 'object' || moduleExports === null) {
            return moduleExports;
        }
        const keys = Object.getOwnPropertyNames(moduleExports);
        const descriptors = Object.getOwnPropertyDescriptors(moduleExports);
        if (keys.every(key => descriptors[key].configurable)) {
            return moduleExports;
        }
        const fixed = Object.create(Object.getPrototypeOf(moduleExports));
        for (const key of keys) {
            Object.defineProperty(fixed, key, {
                value: moduleExports[key],
                writable: true,
                enumerable: descriptors[key].enumerable,
                configurable: true,
            });
        }
        return fixed;
    }

// Upstream resolves the handler file with three `statSync` calls, while the Lambda
// runtime has two further resolution paths. When the runtime uses one of them the
// instrumentation hooks a file that is never loaded, and the handler is never wrapped:
// the function returns normally and no span is produced. `resolveLambdaHandler` returns
// a corrected handler string in exactly that case, and `undefined` otherwise -- see
// `lambdaHandlerResolution.mjs`.
    const lambdaHandler = resolveLambdaHandler();

    const awsLambdaInstrumentation = new AwsLambdaInstrumentation(
        lambdaHandler ? {lambdaHandler} : {}
    );

    // Upstream reads `package.json` next to the handler file to match it against the
    // supported versions, which for the handler are only `*`. Deployment packages usually
    // have no `package.json` there, so every cold start logged "Failed extracting version
    // /var/task". The version is never used, so skip the lookup.
    awsLambdaInstrumentation._extractPackageVersion = () => undefined;

    // Stops the runtime's callback-handler warning for handlers without a callback.
    chooseHandlerWrapperByArity(awsLambdaInstrumentation);

// Override _onRequire on the instance to fix non-configurable exports before patching.
// We can't override init() because it's already called during construction (via enable()).
// _onRequire is called lazily when modules are required, so this override takes effect
// before the Lambda runtime loads the handler.
    const originalOnRequire = awsLambdaInstrumentation._onRequire;
    awsLambdaInstrumentation._onRequire = function (module, exports, name, basedir) {
        return originalOnRequire.call(this, module, makeExportsConfigurable(exports), name, basedir);
    };

    // Passing the meter provider makes the instrumentation force-flush it at handler exit.
    registerInstrumentations({
        instrumentations: [
            awsLambdaInstrumentation
        ],
        tracerProvider,
        meterProvider
    });
}

try {
    const {tracerProvider, meterProvider} = await dash0.init;
    // With the Web Adapter, _HANDLER names a startup script, not a JS export.
    if (process.env._DASH0_WEB_ADAPTER !== 'true') {
        registerLambdaHandler(tracerProvider, meterProvider);
    }

    const disableEsmHook = process.env.DASH0_DISABLE_ESM_HOOK?.toLowerCase() === 'true';

    if (!disableEsmHook) {
        if (Number(process.versions.node.split('.')[0]) >= 26) {
            // Node.js 26 deprecates module.register() (DEP0205). Use the synchronous
            // module.registerHooks() loader there; older runtimes keep the async loader.
            (await import('import-in-the-middle/register-hooks.mjs')).register();

            // The bundle imports `node:http` and `node:https` statically, so Node has built their
            // ES module namespaces before any instrumentation is registered. The http
            // instrumentation patches `request` and `get` on the CommonJS `module.exports` the
            // first time something `require`s the module, and the namespaces keep the original
            // functions until `syncBuiltinESMExports()` runs. An ES module that writes
            // `import https from "https"` gets `module.exports` and is traced; one that writes
            // `import { request } from "https"` (aws-jwt-verify, for one) gets the stale binding
            // and its requests produce no span. Patch now and copy the result into the namespaces,
            // before the handler loads. The async loader used before Node 26 does not need this.
            const nodeRequire = createRequire(import.meta.url);
            nodeRequire('http');
            nodeRequire('https');
            syncBuiltinESMExports();
        } else {
            register('import-in-the-middle/hook.mjs', import.meta.url);
        }
    }

} catch (err) {
    console.error('Error initializing Dash0 tracer:', err);
}
