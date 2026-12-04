/**
 * One AgentArts browser sandbox session per DeepSeek Harness Agent session.
 *
 * ACP serves many conversations from one DSH process, so sessions are keyed by
 * the calling Agent's session id: two conversations never share a browser, and
 * one conversation keeps its cookies, tabs and navigation history across tool
 * calls. Sessions start lazily on the first action, are serialized per key (a
 * click must not race a navigation), and are stopped when they go idle, when
 * the caller asks, or when the plugin unloads.
 *
 * The manager owns no process-wide state outside these maps, so unloading the
 * plugin is enough to release everything.
 *
 * @module dsh-agentarts-browser/session-manager
 */

import { formatError, serviceMessage } from './format.js';

/** Actions that stay meaningful on a freshly started browser. */
const RESTART_SAFE_ACTIONS = new Set([
  'navigate',
  'page',
  'screenshot',
  'tabs',
  'new_tab',
  'refresh',
  'wait',
]);

/** Session name rule from the Browser data plane. */
const SESSION_NAME_PATTERN = /^[a-zA-Z0-9_-]{1,128}$/u;

/**
 * Whether a failure means the cached cloud session no longer exists.
 *
 * @param {unknown} error
 * @returns {boolean}
 */
export function isMissingSessionError(error) {
  const record = /** @type {Record<string, any> | null} */ (error);
  const status = record?.status ?? record?.statusCode;
  if (status === 404 || status === 410) {
    return true;
  }
  const message = error instanceof Error ? error.message : String(error ?? '');
  if (/no active session/iu.test(message)) {
    return true;
  }
  return /session[^.]{0,60}(not found|not exist|expired|invalid|closed|gone|terminated)/iu.test(
    message,
  );
}

/**
 * Whether a failure is the SDK's credential chain reporting that it could not
 * find any credentials at all (`CredentialError`).
 *
 * That error already names the three ways to configure credentials (env,
 * `~/.huaweicloud/credentials`, instance metadata), so it is passed through
 * unchanged instead of being rewritten into a data-plane hint.
 *
 * @param {unknown} error
 * @returns {boolean}
 */
export function isCredentialError(error) {
  if (error === null || typeof error !== 'object') {
    return false;
  }
  const record = /** @type {Record<string, any>} */ (error);
  if (record.name === 'CredentialError') {
    return true;
  }
  const message = error instanceof Error ? error.message : String(record.message ?? '');
  return /could not find valid credentials|ak&sk or idpid&idtokenfile[^\n]*does not exist/iu.test(
    message,
  );
}

/**
 * @param {unknown} value
 * @param {string} fallback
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
 * The control plane reports `access_endpoint` as a bare host name.
 *
 * @param {string} value
 * @returns {string}
 */
function withScheme(value) {
  return /^https?:\/\//iu.test(value) ? value : `https://${value}`;
}

/**
 * Reduce a requested session name to the service's accepted alphabet.
 *
 * @param {string} value
 * @returns {string}
 */
export function sanitizeSessionName(value) {
  const cleaned = String(value)
    .replace(/[^a-zA-Z0-9_-]+/gu, '-')
    .replace(/-+/gu, '-')
    .replace(/^[-_]+|[-_]+$/gu, '')
    .slice(0, 128);
  return cleaned === '' ? 'dsh-session' : cleaned;
}

/**
 * @typedef {{
 *   key: string,
 *   client: any,
 *   browserName: string,
 *   sessionId: string,
 *   sessionName: string,
 *   startedAt: number,
 *   lastUsedAt: number,
 * }} SessionRecord
 */

export class BrowserSessionManager {
  /**
   * @param {{
   *   settings: Record<string, any>,
   *   loadBrowserClass?: () => Promise<any>,
   *   logger?: { debug?: Function, warn?: Function },
   *   now?: () => number,
   * }} options
   */
  constructor(options) {
    const { settings, loadBrowserClass, logger = null, now = () => Date.now() } = options;
    this.settings = settings;
    this.loadBrowserClass =
      loadBrowserClass ??
      (async () => {
        throw new Error('no AgentArts SDK loader was configured');
      });
    this.logger = logger;
    this.now = now;
    /** @type {Map<string, SessionRecord>} */
    this.sessions = new Map();
    /** @type {Map<string, any>} */
    this.clients = new Map();
    /** @type {Map<string, { endpoint: string | null, client: any }>} */
    this.sessionClients = new Map();
    /** @type {Map<string, { endpoint: string | null, apiKeyName: string | null }>} */
    this.resources = new Map();
    /** @type {Map<string, Promise<unknown>>} */
    this.tails = new Map();
    /** @type {ReturnType<typeof setInterval> | null} */
    this.timer = null;
    this.closed = false;
  }

  /**
   * @param {string} message
   */
  debug(message) {
    this.logger?.debug?.(message);
  }

  /**
   * @param {string} message
   */
  warn(message) {
    this.logger?.warn?.(message);
  }

  /**
   * Serialize work per Agent session so one shared browser cannot interleave.
   *
   * @template T
   * @param {string} key
   * @param {() => Promise<T>} task
   * @returns {Promise<T>}
   */
  serialize(key, task) {
    const tail = this.tails.get(key) ?? Promise.resolve();
    const run = tail.then(task, task);
    this.tails.set(
      key,
      run.then(
        () => undefined,
        () => undefined,
      ),
    );
    return run;
  }

  /**
   * Ensure the caller has a Browser client (the control plane needs no session).
   *
   * @param {string} key
   * @returns {Promise<any>}
   */
  async clientFor(key) {
    const cached = this.clients.get(key);
    if (cached !== undefined) {
      return cached;
    }
    const BrowserClass = await this.loadBrowserClass();
    const client = new BrowserClass(
      this.settings.region ?? null,
      text(this.settings.dataEndpoint) === '' ? null : withScheme(text(this.settings.dataEndpoint)),
      this.settings.authType ?? 'API_KEY',
      this.settings.verifySsl ?? true,
    );
    this.clients.set(key, client);
    return client;
  }

  /**
   * Resolve the data plane endpoint for one browser resource.
   *
   * A configured endpoint wins. Otherwise the control plane's `access_endpoint`
   * is authoritative: it is the per-resource gateway host the sandbox sessions
   * are reached through, so most deployments need no endpoint configuration.
   *
   * @param {string} key
   * @param {string} browserName
   * @returns {Promise<string>}
   */
  async resolveDataEndpoint(key, browserName) {
    const configured = text(this.settings.dataEndpoint);
    if (configured !== '') {
      return withScheme(configured);
    }
    const known = this.resources.get(browserName);
    if (known !== undefined && known.endpoint !== null) {
      return known.endpoint;
    }

    const client = await this.clientFor(key);
    let endpoint = null;
    let apiKeyName = null;
    try {
      const listed = await client.listBrowsers(browserName, 0, 50);
      const items = Array.isArray(listed?.items) ? listed.items : [];
      const match = items.find(
        (item) =>
          item !== null &&
          typeof item === 'object' &&
          (item.name === browserName || item.id === browserName),
      );
      if (match !== undefined) {
        endpoint = typeof match.access_endpoint === 'string' ? match.access_endpoint : null;
        apiKeyName = typeof match.api_key_name === 'string' ? match.api_key_name : null;
        if (endpoint === null && typeof match.id === 'string') {
          const detail = await client.getBrowser(match.id);
          endpoint = typeof detail?.access_endpoint === 'string' ? detail.access_endpoint : null;
          apiKeyName = typeof detail?.api_key_name === 'string' ? detail.api_key_name : null;
        }
      }
    } catch (error) {
      // A missing credential chain is the SDK's own actionable diagnostic; keep
      // it instead of masking it as an endpoint-discovery failure.
      if (isCredentialError(error)) {
        throw error;
      }
      this.debug(`endpoint discovery failed: ${formatError(error)}`);
    }

    if (endpoint === null || endpoint === '') {
      throw new Error(
        `cannot resolve the data-plane endpoint of browser "${browserName}": the control plane `
          + 'returned no access_endpoint. Check the resource name with agentarts_browser_admin '
          + '(action=list), or set DSH_AGENTARTS_BROWSER_DATA_ENDPOINT explicitly.',
      );
    }
    const normalized = withScheme(endpoint);
    this.resources.set(browserName, { endpoint: normalized, apiKeyName });
    this.debug(`data-plane endpoint for ${browserName}: ${normalized}`);
    return normalized;
  }

  /**
   * Add the credential guidance a bare "Authentication failed!" lacks.
   *
   * @param {unknown} error
   * @param {string} browserName
   * @returns {unknown}
   */
  explainAuthFailure(error, browserName) {
    const message = formatError(error);
    if (isCredentialError(error)) {
      return error;
    }
    if (!/authenticat|unauthori[sz]ed|forbidden|\b401\b|\b403\b/iu.test(message)) {
      return error;
    }
    const resource = this.resources.get(browserName);
    const authType = this.settings.authType ?? 'API_KEY';
    const hints = [];
    if (authType === 'IAM') {
      hints.push(
        'the session signs data-plane calls with IAM (AK/SK), so the resource must accept that; '
          + 'a resource whose auth_type is API_KEY needs DSH_AGENTARTS_BROWSER_AUTH_TYPE=API_KEY',
      );
    } else {
      hints.push(
        'the session sends the configured API key as a bearer token, so it must be the key behind '
          + `this resource's api_key_name${resource?.apiKeyName ? ` ("${resource.apiKeyName}")` : ''}; `
          + 'set it as DSH_AGENTARTS_BROWSER_API_KEY',
      );
    }
    hints.push("agentarts_browser_admin action=get shows the resource's auth mode");
    return new Error(
      `${message} - the AgentArts browser data plane rejected the credentials. ${hints.join('; ')}.`,
      { cause: error },
    );
  }

  /**
   * The client a session talks to, rebuilt when its endpoint changes.
   *
   * @param {string} key
   * @param {string} endpoint
   * @returns {Promise<any>}
   */
  async sessionClientFor(key, endpoint) {
    const cached = this.sessionClients.get(key);
    if (cached !== undefined && cached.endpoint === endpoint) {
      return cached.client;
    }
    const BrowserClass = await this.loadBrowserClass();
    const client = new BrowserClass(
      this.settings.region ?? null,
      endpoint,
      this.settings.authType ?? 'API_KEY',
      this.settings.verifySsl ?? true,
    );
    this.sessionClients.set(key, { endpoint, client });
    return client;
  }

  /**
   * Run a control-plane call; it needs credentials but no browser session.
   *
   * @template T
   * @param {string} key
   * @param {(client: any) => Promise<T>} task
   * @returns {Promise<T>}
   */
  async withClient(key, task) {
    return this.serialize(key, async () => task(await this.clientFor(key)));
  }

  /** Fail fast with actionable text when the data plane has no API key. */
  assertDataPlaneCredentials() {
    if ((this.settings.authType ?? 'API_KEY') === 'IAM') {
      return;
    }
    if (text(this.settings.apiKey) === '') {
      throw new Error(
        'AgentArts browser sessions use API_KEY authentication, but no API key is configured: '
          + 'set DSH_AGENTARTS_BROWSER_API_KEY (or HUAWEICLOUD_SDK_BROWSER_API_KEY), '
          + 'or configure IAM authentication to sign with AK/SK.',
      );
    }
  }

  /**
   * Fail fast when a call races the plugin's unload.
   *
   * `close()` clears the idle sweeper, so a session created after it would have
   * nobody to reclaim it and would hold a billed cloud sandbox until the
   * service's own `session_timeout`.
   */
  assertMounted() {
    if (this.closed) {
      throw new Error(
        'the browser plugin was unloaded; resend the request once it is mounted again',
      );
    }
  }

  /**
   * Start a session for one Agent session, replacing an incompatible one.
   *
   * @param {string} key
   * @param {{ browserName?: string | null, viewport?: Record<string, any> | null, sessionTimeout?: number | null }} [options]
   * @returns {Promise<Record<string, any>>}
   */
  async start(key, options = {}) {
    return this.serialize(key, () => this.startLocked(key, options));
  }

  /**
   * Start a session while already holding the per-key lock.
   *
   * @param {string} key
   * @param {{ browserName?: string | null, viewport?: Record<string, any> | null, sessionTimeout?: number | null }} [options]
   * @returns {Promise<Record<string, any>>}
   */
  async startLocked(key, options = {}) {
    this.assertMounted();
    this.assertDataPlaneCredentials();

    const browserName = text(options.browserName ?? this.settings.browserName);
    if (browserName === '') {
      throw new Error(
        'no browser resource is configured: set DSH_AGENTARTS_BROWSER_NAME '
          + '(or the plugin config browserName) to an AgentArts browser resource name, '
          + 'or pass browser with this call.',
      );
    }

    const existing = this.sessions.get(key);
    if (existing !== undefined) {
      if (existing.browserName === browserName) {
        existing.lastUsedAt = this.now();
        return {
          browser_name: existing.browserName,
          session_id: existing.sessionId,
          reused: true,
        };
      }
      await this.stopLocked(key);
    }

    const endpoint = await this.resolveDataEndpoint(key, browserName);
    const client = await this.sessionClientFor(key, endpoint);
    const sessionName = this.sessionNameFor(key);
    const timeout = options.sessionTimeout ?? this.settings.sessionTimeout;
    const viewport = options.viewport ?? this.settings.viewport ?? null;
    this.debug(`starting session browser=${browserName} name=${sessionName} timeout=${timeout}`);

    let result;
    try {
      result = await client.startSession(
        browserName,
        sessionName,
        null,
        viewport,
        null,
        this.settings.allowedDomains ?? null,
        this.settings.blockedDomains ?? null,
        null,
        timeout,
        this.settings.apiKey ?? null,
      );
    } catch (error) {
      throw this.explainAuthFailure(error, browserName);
    }

    const sessionId = typeof result?.session_id === 'string' ? result.session_id : '';
    if (sessionId === '') {
      throw new Error(
        `the AgentArts browser service did not return a session id for browser "${browserName}"; `
          + 'check that the resource exists and that this account may start sessions.',
      );
    }

    /** @type {SessionRecord} */
    const record = {
      key,
      client,
      browserName: typeof result.browser_name === 'string' ? result.browser_name : browserName,
      sessionId,
      sessionName,
      startedAt: this.now(),
      lastUsedAt: this.now(),
    };
    this.sessions.set(key, record);
    this.debug(`session ready browser=${record.browserName} session=${sessionId}`);
    return { ...result, reused: false };
  }

  /**
   * Start the session only when the caller does not have a compatible live one.
   *
   * @param {string} key
   * @param {{ browserName?: string | null, viewport?: Record<string, any> | null }} [options]
   * @returns {Promise<SessionRecord>}
   */
  async ensure(key, options = {}) {
    return this.serialize(key, () => this.ensureLocked(key, options));
  }

  /**
   * @param {string} key
   * @param {{ browserName?: string | null, viewport?: Record<string, any> | null }} [options]
   * @returns {Promise<SessionRecord>}
   */
  async ensureLocked(key, options = {}) {
    this.assertMounted();
    const existing = this.sessions.get(key);
    const requested = text(options.browserName ?? this.settings.browserName);
    if (existing !== undefined && (requested === '' || existing.browserName === requested)) {
      existing.lastUsedAt = this.now();
      return existing;
    }
    await this.startLocked(key, options);
    const record = this.sessions.get(key);
    if (record === undefined) {
      throw new Error('browser session start did not produce a session');
    }
    return record;
  }

  /**
   * Stop this Agent session's browser session (no-op when there is none).
   *
   * @param {string} key
   * @returns {Promise<boolean>}
   */
  async stop(key) {
    return this.serialize(key, () => this.stopLocked(key));
  }

  /**
   * @param {string} key
   * @returns {Promise<boolean>}
   */
  async stopLocked(key) {
    const record = this.sessions.get(key);
    if (record === undefined) {
      return false;
    }
    this.sessions.delete(key);
    try {
      await record.client.stopSession(this.settings.apiKey ?? null);
    } catch (error) {
      this.warn(`stopping session ${record.sessionId} failed: ${formatError(error)}`);
      return false;
    }
    return true;
  }

  /**
   * Current session details from the service.
   *
   * @param {string} key
   * @returns {Promise<{ record: SessionRecord, result: Record<string, any> } | null>}
   */
  async status(key) {
    return this.serialize(key, async () => {
      const record = this.sessions.get(key);
      if (record === undefined) {
        return null;
      }
      this.assertDataPlaneCredentials();
      const result = await record.client.getSession(this.settings.apiKey ?? null);
      record.lastUsedAt = this.now();
      return { record, result };
    });
  }

  /**
   * Run one browser operation, starting the session when needed and recovering
   * once from an expired cloud session for actions that are safe on a new one.
   *
   * @param {string} key
   * @param {string} type action type passed to the data plane
   * @param {Record<string, any>} action action arguments
   * @param {{ browserName?: string | null }} [options]
   * @returns {Promise<Record<string, any>>}
   */
  async invoke(key, type, action, options = {}) {
    return this.serialize(key, async () => {
      let record = await this.ensureLocked(key, options);
      try {
        return await this.invokeWith(record, type, action);
      } catch (error) {
        if (!isMissingSessionError(error) || this.closed) {
          throw this.explainAuthFailure(error, record.browserName);
        }
        this.sessions.delete(key);
        if (!RESTART_SAFE_ACTIONS.has(type)) {
          throw new Error(
            `the AgentArts browser session expired before "${type}" ran. `
              + 'Call action=start to open a new session, then retry.',
            { cause: error },
          );
        }
        this.debug(`session expired during "${type}"; restarting once`);
        record = await this.ensureLocked(key, options);
        try {
          return await this.invokeWith(record, type, action);
        } catch (retryError) {
          throw this.explainAuthFailure(retryError, record.browserName);
        }
      }
    });
  }

  /**
   * @param {SessionRecord} record
   * @param {string} type
   * @param {Record<string, any>} action
   * @returns {Promise<Record<string, any>>}
   */
  async invokeWith(record, type, action) {
    this.assertDataPlaneCredentials();
    record.lastUsedAt = this.now();
    const raw = await record.client.invoke(type, action, this.settings.apiKey ?? null);
    // The data plane answers HTTP 200 for a failed action and marks it here; a
    // silent failure would let the model believe the click reached the page.
    if (
      raw !== null &&
      typeof raw === 'object' &&
      /** @type {Record<string, any>} */ (raw).result?.is_error === true
    ) {
      const message = serviceMessage(raw) || 'the browser reported a failed action without a message';
      const error = new Error(`${type} failed: ${message}`);
      // @ts-expect-error - routing code on a plain Error.
      error.code = 'AGENTARTS_BROWSER_ACTION_FAILED';
      throw error;
    }
    return raw;
  }

  /**
   * @param {string} key
   * @returns {string}
   */
  sessionNameFor(key) {
    const configured = text(this.settings.sessionName);
    const base = configured !== '' ? configured : `dsh-${key}`;
    const sanitized = sanitizeSessionName(base);
    return SESSION_NAME_PATTERN.test(sanitized) ? sanitized : 'dsh-session';
  }

  /**
   * Stop sessions that have been idle longer than the configured window.
   *
   * @returns {Promise<number>}
   */
  async stopIdleSessions() {
    const idleTtl = this.settings.idleTtlMs ?? 0;
    if (!(idleTtl > 0)) {
      return 0;
    }
    const now = this.now();
    const stale = [];
    for (const [key, record] of this.sessions) {
      if (now - record.lastUsedAt >= idleTtl) {
        stale.push(key);
      }
    }
    let stopped = 0;
    for (const key of stale) {
      // Re-check under the per-key lock: while this sweep was awaiting an
      // earlier session's stop, a caller may have used this browser again.
      const didStop = await this.serialize(key, async () => {
        const record = this.sessions.get(key);
        if (record === undefined || this.now() - record.lastUsedAt < idleTtl) {
          return false;
        }
        return this.stopLocked(key);
      }).catch(() => false);
      if (didStop) {
        stopped += 1;
      }
    }
    return stopped;
  }

  /**
   * Start the idle sweeper; the returned disposer stops it and every session.
   *
   * @param {number} [intervalMs]
   * @returns {() => Promise<void>}
   */
  startIdleSweeper(intervalMs = 60_000) {
    if (this.timer === null) {
      this.timer = setInterval(() => {
        this.stopIdleSessions().catch((error) => {
          this.warn(`idle sweep failed: ${formatError(error)}`);
        });
      }, Math.max(5_000, intervalMs));
      this.timer.unref?.();
    }
    return () => this.close();
  }

  /**
   * Stop every session and release clients. Safe to call more than once.
   *
   * @returns {Promise<void>}
   */
  async close() {
    this.closed = true;
    if (this.timer !== null) {
      clearInterval(this.timer);
      this.timer = null;
    }
    const records = [...this.sessions.values()];
    this.sessions.clear();
    this.clients.clear();
    this.sessionClients.clear();
    this.resources.clear();
    await Promise.allSettled(
      records.map(async (record) => {
        try {
          await record.client.stopSession(this.settings.apiKey ?? null);
        } catch (error) {
          this.warn(`stopping session ${record.sessionId} on unload failed: ${formatError(error)}`);
        }
      }),
    );
    this.tails.clear();
  }
}
