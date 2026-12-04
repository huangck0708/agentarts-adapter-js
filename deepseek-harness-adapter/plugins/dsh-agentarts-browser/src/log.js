/**
 * Logging for the browser plugin.
 *
 * Plugin diagnostics must never reach a tool result or the model context, so
 * they go to the host logger when the profile mounts one, and only warnings
 * fall back to stderr. `debug` stays silent unless the operator turns it on.
 *
 * @module dsh-agentarts-browser/log
 */

/**
 * @param {any} ctx cordis plugin context
 * @param {string} name plugin name used as the log prefix in the fallback path
 * @param {{ debug?: boolean }} [options]
 * @returns {{ info: (message: string) => void, warn: (message: string) => void, debug: ((message: string) => void) | undefined }}
 */
export function createLogger(ctx, name, options = {}) {
  const host = ctx !== null && typeof ctx === 'object' ? ctx.logger : undefined;
  const prefix = `[${name}]`;

  /**
   * @param {'info' | 'warn'} level
   * @param {string} message
   */
  const emit = (level, message) => {
    if (host !== undefined && host !== null && typeof host[level] === 'function') {
      host[level](message);
      return;
    }
    // The host logger is optional; only warnings are worth a raw stderr line.
    if (level === 'warn') {
      try {
        process.stderr.write(`${prefix} ${message}\n`);
      } catch {
        // Diagnostics are best-effort.
      }
    }
  };

  const debugEnabled = options.debug === true;

  return {
    info: (message) => emit('info', String(message)),
    warn: (message) => emit('warn', String(message)),
    debug: debugEnabled ? (message) => emit('debug', String(message)) : undefined,
  };
}
