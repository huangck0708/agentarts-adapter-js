/**
 * Settings for the AgentArts browser plugin.
 *
 * Two sources, one resolved shape: the environment (`DSH_AGENTARTS_BROWSER_*`
 * plus the SDK's own `HUAWEICLOUD_SDK_*` / `AGENTARTS_*` names) and the loader
 * row's `config` from `cordis.patch.yml` or the profile patch layer. The
 * environment wins, because a hosted DSH process is configured by its
 * deployment; the row is the local fallback. This is the same precedence the
 * sibling `dsh-agentarts-memory` bundle uses.
 *
 * There is no schemastery `Config`: every value is validated here, so
 * `apply()` stays total — a bad value degrades to its default plus a warning
 * instead of failing activation. Credentials are never logged.
 *
 * @module dsh-agentarts-browser/config
 */

/** Default AgentArts browser session timeout in seconds (the service default). */
export const DEFAULT_SESSION_TIMEOUT = 900;

/** Default idle window after which a sandbox session is stopped to release it. */
export const DEFAULT_IDLE_TTL_MS = 15 * 60 * 1000;

/** Default cap for one screenshot kept as a model-facing image. */
export const DEFAULT_MAX_SCREENSHOT_BYTES = 4 * 1024 * 1024;

/** Default cap for tool text output. */
export const DEFAULT_MAX_TEXT_BYTES = 16_000;

/** Data-plane authentication modes the SDK browser client supports. */
export const AUTH_TYPES = ['API_KEY', 'IAM'];

/** Row/environment switch values accepted by `enabled`. */
export const ENABLED_MODES = ['auto', 'true', 'false'];

/**
 * @param {unknown} value
 * @param {string} [fallback]
 * @returns {string}
 */
function text(value, fallback = '') {
  if (value === undefined || value === null) {
    return fallback;
  }
  const trimmed = String(value).trim();
  return trimmed === '' ? fallback : trimmed;
}

/**
 * First non-empty environment value among `names`.
 *
 * @param {NodeJS.ProcessEnv} env
 * @param {readonly string[]} names
 * @returns {string}
 */
function firstEnv(env, names) {
  for (const name of names) {
    const value = text(env[name]);
    if (value !== '') {
      return value;
    }
  }
  return '';
}

/**
 * Parse a boolean-ish value; `undefined`, `''` and unknown words yield the fallback.
 *
 * @param {unknown} value
 * @param {boolean} [fallback]
 * @returns {boolean}
 */
export function parseBoolean(value, fallback = false) {
  if (value === undefined || value === null || value === '') {
    return fallback;
  }
  if (typeof value === 'boolean') {
    return value;
  }
  const lowered = String(value).trim().toLowerCase();
  if (['1', 'true', 'yes', 'on', 'y'].includes(lowered)) {
    return true;
  }
  if (['0', 'false', 'no', 'off', 'n'].includes(lowered)) {
    return false;
  }
  return fallback;
}

/**
 * Parse the `enabled` switch: `true`, `false`, or `'auto'`.
 *
 * `auto` means "active exactly when a browser resource is configured", which
 * keeps the always-mounted bundle out of every session that does not use it.
 *
 * @param {unknown} value
 * @returns {true | false | 'auto'}
 */
export function parseEnabled(value) {
  if (value === undefined || value === null || value === '') {
    return 'auto';
  }
  if (typeof value === 'boolean') {
    return value;
  }
  const lowered = String(value).trim().toLowerCase();
  if (lowered === 'auto') {
    return 'auto';
  }
  if (['1', 'true', 'yes', 'on'].includes(lowered)) {
    return true;
  }
  if (['0', 'false', 'no', 'off'].includes(lowered)) {
    return false;
  }
  return 'auto';
}

/**
 * @param {unknown} value
 * @param {number} fallback
 * @param {number} [min]
 * @param {number} [max]
 * @returns {number}
 */
export function parseInteger(value, fallback, min, max) {
  const parsed = typeof value === 'number' ? value : Number.parseInt(String(value ?? ''), 10);
  if (!Number.isFinite(parsed)) {
    return fallback;
  }
  if (min !== undefined && parsed < min) {
    return min;
  }
  if (max !== undefined && parsed > max) {
    return max;
  }
  return Math.trunc(parsed);
}

/**
 * Parse a comma or whitespace separated list into trimmed, unique, non-empty strings.
 *
 * @param {unknown} value
 * @returns {string[] | null}
 */
export function parseList(value) {
  if (value === undefined || value === null || value === '') {
    return null;
  }
  const items = Array.isArray(value) ? value : String(value).split(/[\s,]+/u);
  const result = [];
  for (const item of items) {
    const entry = text(item);
    if (entry !== '' && !result.includes(entry)) {
      result.push(entry);
    }
  }
  return result.length > 0 ? result : null;
}

/**
 * `true`, `false`, or a CA bundle path, matching the SDK's `verify_ssl` argument.
 *
 * @param {unknown} value
 * @returns {boolean | string}
 */
export function parseVerifySsl(value) {
  if (value === undefined || value === null || value === '') {
    return true;
  }
  const raw = text(value);
  const lowered = raw.toLowerCase();
  if (['1', 'true', 'yes', 'on'].includes(lowered)) {
    return true;
  }
  if (['0', 'false', 'no', 'off'].includes(lowered)) {
    return false;
  }
  return raw;
}

/**
 * Resolve one deployment's browser settings.
 *
 * @param {Record<string, any>} [config] loader row config
 * @param {NodeJS.ProcessEnv} [env] environment to read
 * @returns {{
 *   enabled: true | false | 'auto',
 *   region: string | null,
 *   dataEndpoint: string | null,
 *   authType: 'API_KEY' | 'IAM',
 *   apiKey: string | null,
 *   verifySsl: boolean | string,
 *   browserName: string | null,
 *   sessionName: string | null,
 *   sessionTimeout: number,
 *   viewport: Record<string, any> | null,
 *   allowedDomains: string[] | null,
 *   blockedDomains: string[] | null,
 *   idleTtlMs: number,
 *   screenshotDir: string | null,
 *   maxScreenshotBytes: number,
 *   maxTextBytes: number,
 *   sdkPath: string | null,
 *   sdkModule: unknown,
 *   debug: boolean,
 *   warnings: string[],
 * }}
 */
export function resolveSettings(config = {}, env = process.env) {
  const source = config !== null && typeof config === 'object' ? config : {};
  const warnings = [];

  const enabledRaw = env.DSH_AGENTARTS_BROWSER_ENABLED ?? source.enabled;
  const enabled = parseEnabled(enabledRaw);
  const enabledLooksKnown =
    enabledRaw === undefined ||
    enabledRaw === null ||
    enabledRaw === '' ||
    typeof enabledRaw === 'boolean' ||
    ['auto', '1', 'true', 'yes', 'on', '0', 'false', 'no', 'off']
      .includes(String(enabledRaw).trim().toLowerCase());
  if (!enabledLooksKnown) {
    warnings.push(
      `unknown enabled value "${String(enabledRaw)}"; expected auto, true or false (using auto)`,
    );
  }

  const authTypeRaw = text(
    env.DSH_AGENTARTS_BROWSER_AUTH_TYPE ?? source.authType,
    'API_KEY',
  ).toUpperCase();
  let authType = 'API_KEY';
  if (AUTH_TYPES.includes(authTypeRaw)) {
    authType = /** @type {'API_KEY' | 'IAM'} */ (authTypeRaw);
  } else {
    warnings.push(`unknown authType "${authTypeRaw}"; falling back to API_KEY`);
  }

  const allowedDomains = parseList(
    env.DSH_AGENTARTS_BROWSER_ALLOWED_DOMAINS ?? source.allowedDomains,
  );
  const configuredBlocked = parseList(
    env.DSH_AGENTARTS_BROWSER_BLOCKED_DOMAINS ?? source.blockedDomains,
  );
  const blockedDomains =
    allowedDomains !== null && configuredBlocked !== null ? null : configuredBlocked;
  if (allowedDomains !== null && configuredBlocked !== null) {
    warnings.push(
      'allowedDomains and blockedDomains are mutually exclusive; blockedDomains was dropped',
    );
  }

  let viewport = source.viewport ?? null;
  if (viewport !== null && (typeof viewport !== 'object' || Array.isArray(viewport))) {
    warnings.push('viewport must be an object such as { width: 1280, height: 800 }');
    viewport = null;
  }

  return {
    enabled,
    region:
      firstEnv(env, [
        'DSH_AGENTARTS_BROWSER_REGION',
        'HUAWEICLOUD_SDK_REGION',
        'HUAWEICLOUD_REGION',
        'OS_REGION_NAME',
      ]) ||
      text(source.region) ||
      null,
    // A configured endpoint wins; otherwise the plugin reads the browser
    // resource's access_endpoint, so most deployments configure nothing here.
    dataEndpoint:
      firstEnv(env, [
        'DSH_AGENTARTS_BROWSER_DATA_ENDPOINT',
        'AGENTARTS_BROWSER_DATA_ENDPOINT',
        'AGENTARTS_RUNTIME_DATA_ENDPOINT',
      ]) ||
      text(source.dataEndpoint) ||
      null,
    authType,
    apiKey:
      firstEnv(env, ['DSH_AGENTARTS_BROWSER_API_KEY', 'HUAWEICLOUD_SDK_BROWSER_API_KEY']) ||
      text(source.apiKey) ||
      null,
    verifySsl: parseVerifySsl(env.DSH_AGENTARTS_BROWSER_VERIFY_SSL ?? source.verifySsl),
    browserName:
      firstEnv(env, ['DSH_AGENTARTS_BROWSER_NAME']) || text(source.browserName) || null,
    sessionName:
      firstEnv(env, ['DSH_AGENTARTS_BROWSER_SESSION_NAME']) || text(source.sessionName) || null,
    sessionTimeout: parseInteger(
      env.DSH_AGENTARTS_BROWSER_SESSION_TIMEOUT ?? source.sessionTimeout,
      DEFAULT_SESSION_TIMEOUT,
      60,
      24 * 60 * 60,
    ),
    viewport,
    allowedDomains,
    blockedDomains,
    idleTtlMs: parseInteger(
      env.DSH_AGENTARTS_BROWSER_IDLE_TTL_MS ?? source.idleTtlMs,
      DEFAULT_IDLE_TTL_MS,
      30_000,
      24 * 60 * 60 * 1000,
    ),
    screenshotDir:
      firstEnv(env, ['DSH_AGENTARTS_BROWSER_SCREENSHOT_DIR']) ||
      text(source.screenshotDir) ||
      null,
    maxScreenshotBytes: parseInteger(
      env.DSH_AGENTARTS_BROWSER_MAX_SCREENSHOT_BYTES ?? source.maxScreenshotBytes,
      DEFAULT_MAX_SCREENSHOT_BYTES,
      64 * 1024,
      32 * 1024 * 1024,
    ),
    maxTextBytes: parseInteger(
      env.DSH_AGENTARTS_BROWSER_MAX_TEXT_BYTES ?? source.maxTextBytes,
      DEFAULT_MAX_TEXT_BYTES,
      1024,
      256 * 1024,
    ),
    sdkPath: firstEnv(env, ['AGENTARTS_SDK_PATH']) || text(source.sdkPath) || null,
    sdkModule: source.browserModule ?? null,
    debug: parseBoolean(env.DSH_AGENTARTS_BROWSER_DEBUG ?? source.debug, false),
    warnings,
  };
}

/**
 * Decide whether the tools should be registered at all.
 *
 * `auto` is the default precisely so the bundle can be mounted by every
 * profile (the adapter vendors it unconditionally) without adding two tool
 * schemas to sessions that never touch a cloud browser.
 *
 * @param {ReturnType<typeof resolveSettings>} settings
 * @returns {{ active: boolean, reason: string | null }}
 */
export function activationOf(settings) {
  if (settings.enabled === false) {
    return { active: false, reason: 'disabled by configuration (enabled: false)' };
  }
  if (settings.enabled === true) {
    return { active: true, reason: null };
  }
  if (settings.browserName !== null) {
    return { active: true, reason: null };
  }
  return {
    active: false,
    reason:
      'no browser resource is configured: set DSH_AGENTARTS_BROWSER_NAME (or enabled: true '
      + 'to manage browser resources without starting a session)',
  };
}
