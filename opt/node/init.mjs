import * as dash0 from "./distro/dist/src/distro.js";
import {register} from "module";

try {

    await dash0.init;

// Registering the loader needs `import.meta.url`, which is why this cannot move into the
// distro along with the instrumentations: `distro/tsconfig.json` compiles to CommonJS,
// where `import.meta` does not exist.
    if (Number(process.versions.node.split('.')[0]) >= 26) {
        // Node.js 26 deprecates module.register() (DEP0205). Use the synchronous
        // module.registerHooks() loader there; older runtimes keep the async loader.
        (await import('import-in-the-middle/register-hooks.mjs')).register();
    } else {
        register('import-in-the-middle/hook.mjs', import.meta.url);
    }

} catch (err) {
    console.error('Error initializing Dash0 tracer:', err);
}
