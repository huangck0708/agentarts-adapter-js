/**
 * dsh-agentarts-browser — drive a Huawei Cloud AgentArts cloud browser from
 * DeepSeek Harness.
 *
 * Two Host tools are registered:
 * - `agentarts_browser` starts one managed browser session per conversation and
 *   exposes navigation, input, page inspection and screenshots; and
 * - `agentarts_browser_admin` manages browser resources and saved profiles.
 *
 * The plugin imports no `@deepseek-ai/*` package and resolves the AgentArts SDK
 * lazily, so it can be vendored into any profile without a build step, and a
 * missing SDK is a recoverable tool error rather than an activation failure.
 *
 * `enabled` defaults to `auto`: with no browser resource configured the plugin
 * registers nothing, which keeps the always-mounted bundle out of unrelated
 * sessions. Set `DSH_AGENTARTS_BROWSER_NAME` (or the row's `browserName`) to
 * activate it, or `enabled: true` to manage resources before choosing one.
 *
 * @module @agentarts/dsh-agentarts-browser
 */

import { activationOf, resolveSettings } from './src/config.js';
import { createLogger } from './src/log.js';
import { createBrowserClassLoader } from './src/sdk.js';
import { BrowserSessionManager } from './src/session-manager.js';
import { buildAdminTool, buildBrowserTool } from './src/tools.js';

/** Cordis plugin name used by loader diagnostics. */
export const name = 'dsh-agentarts-browser';

/** The tool registry is the one service this plugin cannot work without. */
export const inject = ['tools'];

/**
 * Mount the browser tools.
 *
 * @param {object} ctx - Cordis plugin context
 * @param {Record<string, any>} [rawConfig] - the row's `config` from the bundle patch
 */
export function apply(ctx, rawConfig = {}) {
  const settings = resolveSettings(rawConfig, process.env);
  const log = createLogger(ctx, name, { debug: settings.debug });
  for (const warning of settings.warnings) {
    log.warn(warning);
  }

  const activation = activationOf(settings);
  if (!activation.active) {
    // Unconfigured is the normal state for a freshly mounted bundle: stay
    // loaded, register nothing, and say why in the log.
    log.info(`inactive — ${activation.reason}`);
    return;
  }

  const manager = new BrowserSessionManager({
    settings,
    loadBrowserClass: createBrowserClassLoader({
      sdkModule: settings.sdkModule,
      sdkPath: settings.sdkPath,
    }),
    logger: {
      debug: settings.debug ? (message) => log.debug(String(message)) : undefined,
      warn: (message) => log.warn(String(message)),
    },
  });

  const tools = [
    buildBrowserTool({ manager, settings, ctx }),
    buildAdminTool({ manager, settings }),
  ];

  /**
   * Register both tools and the idle sweeper, and release every cloud sandbox
   * on unload. `manager.close()` also clears the interval.
   */
  const mount = () => {
    /** @type {Array<() => void>} */
    const disposers = [];
    for (const tool of tools) {
      const dispose = ctx.tools.register(tool);
      if (typeof dispose === 'function') {
        disposers.push(dispose);
      }
    }
    const stopSweeper = manager.startIdleSweeper();
    return () => {
      for (const dispose of disposers) {
        dispose();
      }
      const closing = stopSweeper();
      if (closing !== undefined && typeof closing.catch === 'function') {
        closing.catch((error) => {
          log.warn(`shutdown failed: ${error instanceof Error ? error.message : String(error)}`);
        });
      }
    };
  };

  if (typeof ctx.effect === 'function') {
    ctx.effect(mount, `${name}: browser tools`);
    return;
  }
  mount();
}
