/**
 * Locate the AgentArts Browser client through a lazy module load.
 *
 * The plugin declares `@huaweicloud/agentarts-sdk` as a dependency, but the
 * module is resolved on first use rather than at load time. That keeps a
 * missing or unbuilt SDK a recoverable tool error with a fix-it message instead
 * of a plugin activation failure, and it lets `sdkPath` / `AGENTARTS_SDK_PATH`
 * point at any built copy — including a checkout of `agentarts-sdk-js` before
 * the package is published.
 *
 * Browser interfaces come from `@huaweicloud/agentarts-sdk/sdk/tools/browser`
 * (`Browser`, `browserSession`, `withBrowserSession`, `ACTION_TYPES`); this
 * module only needs the `Browser` class, whose methods the tools map one-to-one.
 *
 * @module dsh-agentarts-browser/sdk
 */

import { createRequire } from 'node:module';
import { existsSync, statSync } from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

/** Package specifiers tried when no explicit path is configured. */
export const SDK_SPECIFIERS = [
  '@huaweicloud/agentarts-sdk/sdk/tools/browser',
  '@huaweicloud/agentarts-sdk',
];

/**
 * The subset of a Browser instance the plugin calls. Declared for reference
 * only; the value always comes from the SDK module.
 *
 * @typedef {{
 *   startSession: Function,
 *   stopSession: Function,
 *   getSession: Function,
 *   invoke: Function,
 *   generateAutomationUrl?: Function,
 *   generateLiveViewUrl?: Function,
 *   saveProfile: Function,
 *   takeControl: Function,
 *   releaseControl: Function,
 *   createBrowser: Function,
 *   listBrowsers: Function,
 *   getBrowser: Function,
 *   updateBrowser: Function,
 *   deleteBrowser: Function,
 *   createBrowserProfile: Function,
 *   listBrowserProfiles: Function,
 *   getBrowserProfile: Function,
 *   deleteBrowserProfile: Function,
 * }} BrowserClass
 */

/** Error code reported when no usable SDK copy was found. */
export const SDK_UNAVAILABLE = 'AGENTARTS_SDK_UNAVAILABLE';

/**
 * @param {string} message
 * @returns {Error & { code: string }}
 */
function sdkError(message) {
  const error = new Error(message);
  // @ts-expect-error - augmenting a plain Error with a routing code.
  error.code = SDK_UNAVAILABLE;
  return /** @type {Error & { code: string }} */ (error);
}

/**
 * Turn a configured directory into the module file that exports the Browser class.
 *
 * Accepts a package directory, a `dist` directory containing the SDK, or the
 * module file itself, so both `AGENTARTS_SDK_PATH=<repo>/packages/agentarts-sdk`
 * and a direct `.../dist/sdk/tools/browser/index.js` work.
 *
 * @param {string} configured
 * @returns {string | null}
 */
export function resolveSdkEntry(configured) {
  const target = path.resolve(configured);
  if (!existsSync(target)) {
    return null;
  }
  if (statSync(target).isFile()) {
    return target;
  }
  const candidates = [
    path.join(target, 'dist', 'sdk', 'tools', 'browser', 'index.js'),
    path.join(target, 'sdk', 'tools', 'browser', 'index.js'),
    path.join(target, 'dist', 'index.js'),
    path.join(target, 'index.js'),
  ];
  for (const candidate of candidates) {
    if (existsSync(candidate) && statSync(candidate).isFile()) {
      return candidate;
    }
  }
  return null;
}

/**
 * Normalize a module object or module namespace into its Browser class.
 *
 * @param {unknown} moduleValue
 * @returns {BrowserClass | null}
 */
export function browserClassOf(moduleValue) {
  const value = /** @type {Record<string, any> | null} */ (moduleValue);
  if (value === null || typeof value !== 'object') {
    return null;
  }
  if (typeof value.Browser === 'function') {
    return /** @type {BrowserClass} */ (value.Browser);
  }
  return null;
}

/**
 * Build a memoizing loader that returns the SDK's `Browser` class.
 *
 * @param {{
 *   sdkModule?: unknown,
 *   sdkPath?: string | null,
 *   importer?: (specifier: string) => Promise<unknown>,
 * }} options
 * @returns {() => Promise<BrowserClass>}
 */
export function createBrowserClassLoader(options = {}) {
  const { sdkModule = null, sdkPath = null, importer } = options;
  const load = importer ?? (async (specifier) => import(specifier));
  /** @type {Promise<BrowserClass> | null} */
  let pending = null;

  const attempt = async () => {
    if (sdkModule !== null && sdkModule !== undefined) {
      const fromConfig = browserClassOf(sdkModule);
      if (fromConfig === null) {
        throw sdkError('the configured browserModule does not export a Browser class');
      }
      return fromConfig;
    }

    if (sdkPath) {
      const entry = resolveSdkEntry(sdkPath);
      if (entry === null) {
        throw sdkError(
          `AGENTARTS_SDK_PATH/sdkPath does not contain a built AgentArts SDK: ${sdkPath}. `
            + 'Point it at the @huaweicloud/agentarts-sdk package directory (which must contain dist/).',
        );
      }
      const loaded = browserClassOf(await load(pathToFileURL(entry).href));
      if (loaded === null) {
        throw sdkError(`the module at ${entry} does not export a Browser class`);
      }
      return loaded;
    }

    const failures = [];
    for (const specifier of SDK_SPECIFIERS) {
      try {
        const loaded = browserClassOf(await load(specifier));
        if (loaded !== null) {
          return loaded;
        }
        failures.push(`${specifier}: no Browser export`);
      } catch (error) {
        failures.push(`${specifier}: ${errorMessage(error)}`);
      }
    }

    // Last resort: resolve from the working directory a caller launched the
    // agent in, which covers a checkout that has not been linked into the profile.
    try {
      const require = createRequire(path.join(process.cwd(), 'noop.js'));
      const packageJson = require.resolve('@huaweicloud/agentarts-sdk/package.json');
      const entry = path.join(path.dirname(packageJson), 'dist', 'index.js');
      if (existsSync(entry)) {
        const loaded = browserClassOf(await load(pathToFileURL(entry).href));
        if (loaded !== null) {
          return loaded;
        }
        failures.push(`${entry}: no Browser export`);
      }
    } catch (error) {
      failures.push(`resolve from cwd: ${errorMessage(error)}`);
    }

    throw sdkError(
      'the AgentArts SDK is not available to this plugin. '
        + 'Install @huaweicloud/agentarts-sdk with the profile, or build a local copy '
        + '(in agentarts-sdk-js: `pnpm --filter @huaweicloud/agentarts-sdk build`) and set '
        + 'AGENTARTS_SDK_PATH to the built @huaweicloud/agentarts-sdk package directory. '
        + `Attempts — ${failures.join('; ')}`,
    );
  };

  return () => {
    if (pending === null) {
      pending = attempt();
      // A failed load is retried on the next call instead of being cached.
      pending.catch(() => {
        pending = null;
      });
    }
    return pending;
  };
}

/**
 * @param {unknown} error
 * @returns {string}
 */
export function errorMessage(error) {
  if (error instanceof Error) {
    return error.message;
  }
  return String(error);
}
