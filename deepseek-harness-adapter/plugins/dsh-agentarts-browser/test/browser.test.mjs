import assert from 'node:assert/strict';
import { mkdtempSync, existsSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';

import { apply, name as pluginName } from '../index.js';
import { activationOf, parseList, parseVerifySsl, resolveSettings } from '../src/config.js';
import {
  SDK_UNAVAILABLE,
  browserClassOf,
  createBrowserClassLoader,
  resolveSdkEntry,
} from '../src/sdk.js';
import { BrowserSessionManager, sanitizeSessionName } from '../src/session-manager.js';
import { buildAdminTool, buildBrowserTool, renderResult } from '../src/tools.js';
import {
  extractScreenshotImage,
  formatTabList,
  redactBinary,
  summarize,
  truncate,
} from '../src/format.js';

/** A 1x1 PNG; its signature is what screenshot decoding checks. */
const PNG_BASE64 =
  'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==';

/**
 * A PNG payload of at least `size` bytes: the 1x1 PNG plus trailing padding,
 * which decoders ignore and the signature check accepts.
 *
 * @param {number} size
 * @returns {string}
 */
function paddedPngBase64(size) {
  const base = Buffer.from(PNG_BASE64, 'base64');
  const buffer = Buffer.concat([base, Buffer.alloc(Math.max(0, size - base.length))]);
  return buffer.toString('base64');
}

/**
 * Run a callback with a temporary environment.
 *
 * @param {Record<string, string | undefined>} values
 * @param {() => Promise<void> | void} run
 */
async function withEnv(values, run) {
  const previous = new Map();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, process.env[key]);
    if (value === undefined) {
      delete process.env[key];
    } else {
      process.env[key] = value;
    }
  }
  try {
    await run();
  } finally {
    for (const [key, value] of previous) {
      if (value === undefined) {
        delete process.env[key];
      } else {
        process.env[key] = value;
      }
    }
  }
}

/**
 * A minimal stand-in for the DSH plugin context. Effects run immediately, as
 * Cordis applies them, and `dispose()` runs their disposers as unload would.
 *
 * @param {Record<string, any>} [services]
 */
function createFakeContext(services = {}) {
  const definitions = [];
  const disposers = [];
  return {
    tools: {
      register(definition) {
        definitions.push(definition);
        return () => {
          const index = definitions.indexOf(definition);
          if (index !== -1) {
            definitions.splice(index, 1);
          }
        };
      },
    },
    effect(factory) {
      const dispose = factory();
      if (typeof dispose === 'function') {
        disposers.push(dispose);
      }
      return () => {};
    },
    get(serviceName) {
      return services[serviceName];
    },
    logger: services.logger,
    definitions,
    /** Run every registered effect disposer, as unload would. */
    dispose() {
      while (disposers.length > 0) {
        const dispose = disposers.pop();
        dispose();
      }
    },
  };
}

/**
 * A recording fake of the SDK's `Browser` class.
 *
 * @param {{ startError?: Error, invokeError?: Error | ((type: string) => Error), invoke?: (type: string, action: Record<string, any>) => any }} [options]
 */
function createFakeSdk(options = {}) {
  const calls = { start: [], stop: [], invoke: [], list: [], created: [] };
  const instances = [];
  let serial = 0;
  class FakeBrowser {
    constructor(region, dataEndpoint, authType, verifySsl) {
      this.connect = { region, dataEndpoint, authType, verifySsl };
      this.sessionId = null;
      this.calls = calls;
      instances.push(this);
    }

    async startSession(
      browserName,
      sessionName,
      sessionId,
      viewport,
      profileConfiguration,
      allowedDomains,
      blockedDomains,
      proxyConfiguration,
      sessionTimeout,
      apiKey,
    ) {
      calls.start.push({
        browserName,
        sessionName,
        viewport,
        allowedDomains,
        blockedDomains,
        sessionTimeout,
        apiKey,
      });
      if (options.startError !== undefined) {
        throw options.startError;
      }
      serial += 1;
      this.sessionId = `session-${serial}`;
      return {
        browser_name: browserName,
        session_id: this.sessionId,
        session_timeout: sessionTimeout,
        streams: {
          automation_stream: { stream_endpoint: 'wss://automation.example/ws' },
          live_view_stream: { stream_endpoint: 'wss://live.example/ws' },
        },
      };
    }

    async stopSession(apiKey) {
      calls.stop.push({ sessionId: this.sessionId, apiKey });
      this.sessionId = null;
      return true;
    }

    async getSession(apiKey) {
      return { session_id: this.sessionId, status: 'running', apiKeySeen: apiKey ?? null };
    }

    async invoke(type, action, apiKey) {
      calls.invoke.push({ type, action, apiKey });
      if (options.invokeError !== undefined) {
        if (typeof options.invokeError === 'function') {
          throw options.invokeError(type);
        }
        throw options.invokeError;
      }
      if (options.invoke !== undefined) {
        return options.invoke(type, action);
      }
      return { ok: true };
    }

    async takeControl(clientToken, apiKey) {
      calls.invoke.push({ type: 'take_control', action: { clientToken }, apiKey });
      return { ok: true };
    }

    async releaseControl(clientToken, apiKey) {
      calls.invoke.push({ type: 'release_control', action: { clientToken }, apiKey });
      return { ok: true };
    }

    async saveProfile(profileId, apiKey) {
      calls.invoke.push({ type: 'save_profile', action: { profileId }, apiKey });
      return { ok: true };
    }

    async listBrowsers(name, offset, limit) {
      calls.list.push({ name: name ?? null, offset, limit });
      const wanted = typeof name === 'string' && name !== '' ? name : 'web-test';
      return {
        items: [
          {
            id: wanted === 'web-test' ? '11111111-2222-3333-4444-555555555555' : `id-${wanted}`,
            name: wanted,
            auth_type: 'API_KEY',
            status: 'ACTIVE',
            api_key_name: 'APIKey-test',
            access_endpoint: `gw-${wanted}.example.com`,
          },
        ],
        total_count: 1,
      };
    }

    async getBrowser(browserId) {
      return { id: browserId, name: 'web-test' };
    }

    async createBrowser(browserName, authType, apiKeyName) {
      calls.created.push({ browserName, authType, apiKeyName });
      return { id: 'new-id', name: browserName, auth_type: authType };
    }

    async deleteBrowser(browserId) {
      calls.deleted = browserId;
      return true;
    }

    async listBrowserProfiles() {
      return { items: [{ id: 'profile-1', name: 'work' }], total_count: 1 };
    }

    async getBrowserProfile(profileId) {
      return { id: profileId };
    }

    async createBrowserProfile(profileName) {
      return { id: 'profile-2', name: profileName };
    }

    async deleteBrowserProfile(profileId) {
      calls.deletedProfile = profileId;
      return true;
    }
  }
  return { FakeBrowser, calls, instances };
}

/**
 * Build settings, manager and tools for one test.
 *
 * @param {Record<string, any>} [overrides]
 * @param {ReturnType<typeof createFakeSdk>} [sdk]
 */
function createHarness(overrides = {}, sdk = createFakeSdk()) {
  const settings = resolveSettings(
    {
      browserName: 'web-test',
      apiKey: 'test-api-key',
      ...overrides,
    },
    {},
  );
  const manager = new BrowserSessionManager({
    settings,
    loadBrowserClass: async () => sdk.FakeBrowser,
  });
  const services = overrides.services ?? {};
  const ctx = createFakeContext(services);
  const browserTool = buildBrowserTool({ manager, settings, ctx });
  const adminTool = buildAdminTool({ manager, settings });
  return { settings, manager, sdk, ctx, browserTool, adminTool };
}

/**
 * @param {any} tool
 * @param {any} args
 * @param {string} [sessionId]
 */
function run(tool, args, sessionId = 'agent-session-1') {
  return tool.execute(args, { agent: { session: { id: sessionId } } });
}

test('plugin: exports a stable name and registers both tools from the environment', async () => {
  assert.equal(pluginName, 'dsh-agentarts-browser');
  const ctx = createFakeContext();
  await withEnv(
    {
      DSH_AGENTARTS_BROWSER_ENABLED: '1',
      DSH_AGENTARTS_BROWSER_NAME: 'web-test',
      DSH_AGENTARTS_BROWSER_API_KEY: 'key-from-env',
      HUAWEICLOUD_SDK_AK: 'ak',
      HUAWEICLOUD_SDK_SK: 'sk',
    },
    async () => {
      apply(ctx, {});
      assert.deepEqual(
        ctx.definitions.map((definition) => definition.name).sort(),
        ['agentarts_browser', 'agentarts_browser_admin'],
      );
      const browser = ctx.definitions.find((entry) => entry.name === 'agentarts_browser');
      assert.equal(browser.parameters.required[0], 'action');
      const admin = ctx.definitions.find((entry) => entry.name === 'agentarts_browser_admin');
      assert.deepEqual(admin.output.schema, browser.output.schema);
      ctx.dispose();
      assert.equal(ctx.definitions.length, 0, 'unload unregisters both tools');
    },
  );
});

test('plugin: stays inert until a browser resource is configured', async () => {
  await withEnv(
    {
      DSH_AGENTARTS_BROWSER_ENABLED: undefined,
      DSH_AGENTARTS_BROWSER_NAME: undefined,
    },
    async () => {
      const ctx = createFakeContext();
      apply(ctx, {});
      assert.equal(ctx.definitions.length, 0, 'enabled: auto with no resource registers nothing');
      assert.equal(ctx.dispose(), undefined);
    },
  );

  await withEnv({ DSH_AGENTARTS_BROWSER_ENABLED: '0', DSH_AGENTARTS_BROWSER_NAME: 'web-test' }, async () => {
    const ctx = createFakeContext();
    apply(ctx, {});
    assert.equal(ctx.definitions.length, 0, 'enabled: false wins over a configured resource');
  });

  await withEnv({ DSH_AGENTARTS_BROWSER_NAME: undefined }, async () => {
    const ctx = createFakeContext();
    // enabled: true is the discovery mode: admin actions need no resource name.
    apply(ctx, { enabled: true });
    assert.deepEqual(
      ctx.definitions.map((definition) => definition.name).sort(),
      ['agentarts_browser', 'agentarts_browser_admin'],
    );
    apply(createFakeContext(), { enabled: 'auto', browserName: 'web-test' });
  });
});

test('browser tool: starts one session per conversation and reuses it', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();

    const first = await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.match(first.text, /Navigated to https:\/\/example\.com\./);

    const second = await run(browserTool, { action: 'click', x: 12, y: 34 });
    assert.match(second.text, /Clicked left button at \(12, 34\)/);

    const third = await run(browserTool, { action: 'type', text: 'hello' });
    assert.match(third.text, /Typed 5 characters/);

    assert.equal(sdk.calls.start.length, 1, 'one cloud session for three actions');
    assert.equal(sdk.calls.start[0].browserName, 'web-test');
    assert.match(sdk.calls.start[0].sessionName, /^dsh-agent-session-1$/);
    assert.equal(sdk.calls.start[0].apiKey, 'test-api-key');
    assert.equal(sdk.calls.start[0].sessionTimeout, 900);
    assert.deepEqual(
      sdk.calls.invoke.map((call) => call.type),
      ['navigate', 'mouse_click', 'key_type'],
    );
    assert.deepEqual(sdk.calls.invoke[1].action, { x: 12, y: 34, button: 'left', click_count: 1 });
    assert.deepEqual(sdk.calls.invoke[2].action, { text: 'hello' });
  });
});

test('browser tool: two conversations never share a browser', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    await run(browserTool, { action: 'navigate', url: 'https://a.example' }, 'session-a');
    await run(browserTool, { action: 'navigate', url: 'https://b.example' }, 'session-b');
    assert.equal(sdk.calls.start.length, 2);
    assert.match(sdk.calls.start[0].sessionName, /dsh-session-a$/);
    assert.match(sdk.calls.start[1].sessionName, /dsh-session-b$/);
  });
});

test('browser tool: data-plane endpoint is discovered from the browser resource', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    const sessionClient = sdk.instances.find((instance) => instance.connect.dataEndpoint !== null);
    assert.ok(sessionClient, 'a session client was built with a discovered endpoint');
    assert.equal(sessionClient.connect.dataEndpoint, 'https://gw-web-test.example.com');
    assert.equal(sessionClient.connect.authType, 'API_KEY');
    assert.ok(sdk.calls.list.length >= 1, 'the control plane supplied the endpoint');
  });
});

test('browser tool: a configured endpoint skips discovery', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness({ dataEndpoint: 'browser.gw.example.com' });
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.equal(sdk.calls.list.length, 0, 'no discovery call was needed');
    assert.ok(
      sdk.instances.some(
        (instance) => instance.connect.dataEndpoint === 'https://browser.gw.example.com',
      ),
    );
  });
});

test('browser tool: a resource without an endpoint names the fix', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    class EndpointlessBrowser {
      async listBrowsers() {
        return { items: [{ id: 'id-1', name: 'web-test' }], total_count: 1 };
      }

      async getBrowser() {
        return { id: 'id-1', name: 'web-test' };
      }
    }
    const settings = resolveSettings({ browserName: 'web-test', apiKey: 'k' }, {});
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => EndpointlessBrowser,
    });
    const tool = buildBrowserTool({ manager, settings, ctx: createFakeContext() });
    await assert.rejects(
      run(tool, { action: 'navigate', url: 'https://example.com' }),
      /set DSH_AGENTARTS_BROWSER_DATA_ENDPOINT/,
    );
  });
});

test('browser tool: a text-only model route gets a screenshot file instead of an image', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'agentarts-browser-'));
    try {
      const sdk = createFakeSdk({
        invoke: (type) => (type === 'screenshot' ? { data: PNG_BASE64 } : { ok: true }),
      });
      const { browserTool } = createHarness(
        {
          screenshotDir: directory,
          services: {
            llm: {
              async resolveModelInfo() {
                return { inputModalities: ['text'] };
              },
            },
            attachments: {
              async saveImage() {
                throw new Error('should not store an image for a text-only route');
              },
            },
          },
        },
        sdk,
      );
      const exec = {
        agent: {
          options: { provider: 'deepseek', model: 'text-only' },
          session: { id: 'agent-session-1' },
        },
      };
      const result = await browserTool.execute({ action: 'screenshot' }, exec);
      assert.equal(result.image, undefined);
      assert.match(result.text, /does not accept images/);
      assert.match(result.text, /Screenshot saved to/);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

test('browser tool: data-plane auth failures name the credential to fix', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const apiKeySdk = createFakeSdk({
      startError: new Error('Tools API Error: Authentication failed!'),
    });
    const apiKeyHarness = createHarness({}, apiKeySdk);
    await assert.rejects(
      run(apiKeyHarness.browserTool, { action: 'navigate', url: 'https://example.com' }),
      (error) => {
        assert.match(error.message, /Authentication failed!/);
        assert.match(error.message, /rejected the credentials/);
        assert.match(error.message, /api_key_name \("APIKey-test"\)/);
        assert.match(error.message, /DSH_AGENTARTS_BROWSER_API_KEY/);
        return true;
      },
    );

    const iamSdk = createFakeSdk({
      startError: new Error('Tools API Error: Authentication failed!'),
    });
    const iamHarness = createHarness({ authType: 'IAM' }, iamSdk);
    await assert.rejects(
      run(iamHarness.browserTool, { action: 'navigate', url: 'https://example.com' }),
      /DSH_AGENTARTS_BROWSER_AUTH_TYPE=API_KEY/,
    );
  });
});

test('browser tool: a different resource name replaces the session', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    const result = await run(browserTool, {
      action: 'navigate',
      url: 'https://example.com',
      browser: 'web-other',
    });
    assert.match(result.text, /navigate/i);
    assert.equal(sdk.calls.stop.length, 1, 'the previous browser session was released');
    assert.deepEqual(
      sdk.calls.start.map((call) => call.browserName),
      ['web-test', 'web-other'],
    );
  });
});

test('browser tool: stop releases the sandbox and a later action restarts it', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    const stopped = await run(browserTool, { action: 'stop' });
    assert.match(stopped.text, /stopped/);
    assert.equal(sdk.calls.stop.length, 1);
    const again = await run(browserTool, { action: 'stop' });
    assert.match(again.text, /No browser session was running/);
    await run(browserTool, { action: 'page' });
    assert.equal(sdk.calls.start.length, 2);
  });
});

test('browser tool: an expired session restarts for a safe action and refuses otherwise', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    let failNext = true;
    const sdk = createFakeSdk({
      invoke: (type) => {
        if (failNext && type === 'navigate') {
          failNext = false;
          const error = new Error('session not found: session-1');
          error.status = 404;
          throw error;
        }
        return { ok: true };
      },
    });
    const { browserTool } = createHarness({}, sdk);
    const result = await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.match(result.text, /Navigated/);
    assert.equal(sdk.calls.start.length, 2, 'the session was recreated once');

    const clickSdk = createFakeSdk({
      invokeError: Object.assign(new Error('session expired'), { status: 410 }),
    });
    const harness = createHarness({}, clickSdk);
    await assert.rejects(
      run(harness.browserTool, { action: 'click', x: 1, y: 2 }),
      /session expired before "mouse_click" ran\. Call action=start/,
    );
    assert.equal(clickSdk.calls.invoke.length, 1, 'a click is not retried on a fresh browser');
  });
});

test('browser tool: screenshots become a model-facing image', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const saved = [];
    const sdk = createFakeSdk({
      invoke: (type) => (type === 'screenshot' ? { result: { data: PNG_BASE64 } } : { ok: true }),
    });
    const { browserTool } = createHarness(
      {
        services: {
          attachments: {
            async saveImage({ data, mediaType, name }) {
              saved.push({ bytes: data.length, mediaType, name });
              return {
                attachmentId: 'attachment-1',
                mediaType,
                bytes: data.length,
                width: 1280,
                height: 720,
                name,
              };
            },
          },
        },
      },
      sdk,
    );
    const result = await run(browserTool, { action: 'screenshot' });
    assert.equal(saved.length, 1);
    assert.equal(saved[0].mediaType, 'image/png');
    assert.match(result.text, /Screenshot of the current viewport \(image\/png, 1280x720 px\)/);
    assert.equal(result.image.attachmentId, 'attachment-1');

    const blocks = renderResult({ action: 'screenshot' }, result);
    assert.equal(blocks.length, 2);
    assert.equal(blocks[0].type, 'text');
    assert.deepEqual(blocks[1], {
      type: 'image',
      attachment: {
        attachmentId: 'attachment-1',
        mediaType: 'image/png',
        bytes: blocks[1].attachment.bytes,
        width: 1280,
        height: 720,
        name: 'agentarts-browser-jpeg.jpg',
      },
    });
    assert.equal(blocks[1].attachment.bytes, Buffer.from(PNG_BASE64, 'base64').length);
  });
});

test('browser tool: screenshots fall back to a file without an attachment service', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const directory = mkdtempSync(path.join(tmpdir(), 'agentarts-browser-'));
    try {
      const sdk = createFakeSdk({
        invoke: (type) => (type === 'screenshot' ? { data: PNG_BASE64 } : { ok: true }),
      });
      const { browserTool } = createHarness({ screenshotDir: directory }, sdk);
      const result = await run(browserTool, { action: 'screenshot' });
      assert.equal(result.image, undefined);
      const match = /Screenshot saved to (.+?) \(no attachment service/.exec(result.text);
      assert.ok(match, result.text);
      assert.ok(existsSync(match[1]), 'the screenshot file exists');
      assert.equal(readFileSync(match[1]).length, Buffer.from(PNG_BASE64, 'base64').length);
      assert.match(result.text, /read_image/);
    } finally {
      rmSync(directory, { recursive: true, force: true });
    }
  });
});

test('browser tool: oversized and non-image screenshot responses stay actionable', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const big = paddedPngBase64(200 * 1024);
    const png = createFakeSdk({
      invoke: (type) => (type === 'screenshot' ? { data: big } : { ok: true }),
    });
    const small = createHarness({ maxScreenshotBytes: 64 * 1024 }, png);
    const oversized = await run(small.browserTool, { action: 'screenshot' });
    assert.match(oversized.text, /above the 65536-byte cap/);
    assert.equal(oversized.image, undefined);

    const linked = createFakeSdk({
      invoke: (type) =>
        type === 'screenshot' ? { result: { screenshot_url: 'https://cdn.example/shot.png' } } : { ok: true },
    });
    const withLink = createHarness({}, linked);
    const linkResult = await run(withLink.browserTool, { action: 'screenshot' });
    assert.match(linkResult.text, /screenshot link/);
    assert.match(linkResult.text, /https:\/\/cdn\.example\/shot\.png/);

    const opaque = createFakeSdk({
      invoke: (type) => (type === 'screenshot' ? { status: 'done' } : { ok: true }),
    });
    const withOpaque = createHarness({}, opaque);
    const opaqueResult = await run(withOpaque.browserTool, { action: 'screenshot' });
    assert.match(opaqueResult.text, /did not contain image bytes/);
  });
});

test('browser tool: page, tabs and status are readable projections', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    // Shapes captured from the live data plane:
    // { result: { content: { "0": { type, text } }, is_error, structured_content } }
    const sdk = createFakeSdk({
      invoke: (type) => {
        if (type === 'get_page_info') {
          return {
            result: {
              content: {
                0: { type: 'text', text: '{"url": "https://example.com/a", "title": "Example"}' },
              },
              is_error: false,
              structured_content: {
                action_id: 'act-1',
                execution_time: 1,
                current_url: 'https://example.com/a',
                page_title: 'Example',
              },
            },
          };
        }
        if (type === 'list_tabs') {
          return {
            result: {
              content: { 0: { type: 'text', text: '2 tabs' } },
              is_error: false,
              structured_content: {
                action_id: 'act-2',
                execution_time: 1,
                tabs: {
                  0: { tab_id: 'tab-1', url: 'https://example.com/a', title: 'Example', active: false },
                  1: { tab_id: 'tab-2', url: 'https://example.com/docs', title: 'Docs', active: true },
                },
              },
            },
          };
        }
        return { ok: true };
      },
    });
    const { browserTool } = createHarness({}, sdk);
    const page = await run(browserTool, { action: 'page' });
    assert.match(page.text, /Title: Example/);
    assert.match(page.text, /URL: https:\/\/example\.com\/a/);
    assert.doesNotMatch(page.text, /action_id/, 'bookkeeping fields stay out of the projection');

    const tabs = await run(browserTool, { action: 'tabs' });
    assert.match(tabs.text, /2 open tabs:/);
    assert.match(tabs.text, /\* tab-2 Docs/);
    assert.match(tabs.text, /- tab-1 Example/);

    const status = await run(browserTool, { action: 'status' });
    assert.match(status.text, /Browser: web-test/);
    assert.match(status.text, /Session: session-1/);
  });
});

test('browser tool: status reports streams without handing their endpoints to the model', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    class StreamingBrowser {
      constructor() {
        this.sessionId = null;
      }

      async startSession(browserName, sessionName) {
        this.sessionId = 'stream-session';
        return { browser_name: browserName, session_id: this.sessionId };
      }

      async getSession() {
        return {
          browser_name: 'web-test',
          session_id: 'stream-session',
          status: 'Healthy',
          streams: {
            automation_stream: { stream_endpoint: 'wss://automation.example/ws?token=secret' },
            live_view_stream: { stream_endpoint: 'wss://live.example/ws?token=secret' },
          },
        };
      }

      async stopSession() {
        return true;
      }
    }

    const settings = resolveSettings(
      { browserName: 'web-test', apiKey: 'k', dataEndpoint: 'https://gw.example' },
      {},
    );
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => StreamingBrowser,
    });
    const tool = buildBrowserTool({ manager, settings, ctx: createFakeContext() });
    const exec = { agent: { session: { id: 'stream-session' } } };
    await tool.execute({ action: 'start' }, exec);
    const result = await tool.execute({ action: 'status' }, exec);
    assert.match(result.text, /Streams: automation_stream, live_view_stream/);
    assert.doesNotMatch(result.text, /wss:\/\//);
    assert.doesNotMatch(result.text, /token=secret/);
    await manager.close();
  });
});

test('browser tool: a failed action reported inside a 200 response fails the call', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const sdk = createFakeSdk({
      invoke: (type) =>
        type === 'switch_tab'
          ? {
              result: {
                content: {
                  0: {
                    type: 'text',
                    text: "CDP error: {'code': -32602, 'message': 'No target with given id found'}",
                  },
                },
                is_error: true,
                structured_content: { action_id: 'act-3', execution_time: 19 },
              },
            }
          : { ok: true },
    });
    const { browserTool } = createHarness({}, sdk);
    await assert.rejects(
      run(browserTool, { action: 'switch_tab', tabId: 'no-such-tab' }),
      /switch_tab failed: CDP error: .*No target with given id found/,
    );
  });
});

test('browser tool: navigation reports a redirect landing URL', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const sdk = createFakeSdk({
      invoke: (type) =>
        type === 'navigate'
          ? {
              result: {
                content: { 0: { type: 'text', text: 'navigated' } },
                is_error: false,
                structured_content: {
                  action_id: 'act-4',
                  execution_time: 925,
                  current_url: 'https://www.example.com/',
                },
              },
            }
          : { ok: true },
    });
    const { browserTool } = createHarness({}, sdk);
    const result = await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.match(result.text, /Navigated to https:\/\/example\.com\./);
    assert.match(result.text, /landed on https:\/\/www\.example\.com\//);
  });
});

test('browser tool: human handoff and profile saving use the session client', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    const control = await run(browserTool, { action: 'take_control' });
    assert.match(control.text, /Automation paused/);
    const release = await run(browserTool, { action: 'release_control' });
    assert.match(release.text, /Automation resumed/);
    const save = await run(browserTool, { action: 'save_profile', profileId: 'profile-9' });
    assert.match(save.text, /profile-9/);
    assert.deepEqual(
      sdk.calls.invoke.map((call) => call.type),
      ['take_control', 'release_control', 'save_profile'],
    );
  });
});

test('browser tool: argument mistakes produce corrective messages', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { browserTool } = createHarness();
    await assert.rejects(run(browserTool, { action: 'navigate' }), /url is required/);
    await assert.rejects(run(browserTool, { action: 'click', y: 1 }), /x is required and must be a number/);
    await assert.rejects(
      run(browserTool, { action: 'scroll', x: 1, y: 1 }),
      /scroll needs a non-zero deltaY/,
    );
    await assert.rejects(run(browserTool, { action: 'shortcut' }), /shortcut requires keys/);
    await assert.rejects(run(browserTool, { action: 'key' }), /key is required/);
    await assert.rejects(
      run(browserTool, { action: 'click', x: 1, y: 1, button: 'side' }),
      /button must be one of/,
    );
    await assert.rejects(run(browserTool, { action: 'fly' }), /unknown action "fly"/);
    await assert.rejects(run(browserTool, {}), /action is required/);
  });
});

test('browser tool: only absolute http(s) URLs reach the data plane', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool } = createHarness();
    await assert.rejects(
      run(browserTool, { action: 'navigate', url: 'file:///etc/passwd' }),
      /url must use http or https, received "file:"/,
    );
    await assert.rejects(
      run(browserTool, { action: 'navigate', url: 'javascript:alert(1)' }),
      /url must use http or https, received "javascript:"/,
    );
    await assert.rejects(
      run(browserTool, { action: 'navigate', url: 'example.com' }),
      /url must be an absolute http\(s\) URL/,
    );
    await assert.rejects(
      run(browserTool, { action: 'new_tab', url: 'data:text/html,<h1>x</h1>' }),
      /url must use http or https, received "data:"/,
    );
    assert.equal(sdk.calls.invoke.length, 0, 'no action reached the service');

    const blank = await run(browserTool, { action: 'new_tab' });
    assert.match(blank.text, /Opened a new blank tab/);
    const navigated = await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.match(navigated.text, /Navigated/);
  });
});

test('browser tool: missing configuration names the fix and never pre-checks env AK/SK', async () => {
  // A configured data endpoint makes the session path control-plane-free, so a
  // deployment whose credentials come from the SDK's profile file or instance
  // metadata must still be able to start a session.
  await withEnv({ HUAWEICLOUD_SDK_AK: undefined, HUAWEICLOUD_SDK_SK: undefined }, async () => {
    const { sdk, browserTool } = createHarness({ dataEndpoint: 'https://gw.example' });
    const result = await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.match(result.text, /Navigated to https:\/\/example\.com/);
    assert.equal(sdk.calls.start.length, 1);
    assert.equal(sdk.calls.list.length, 0, 'no control-plane call was needed');
  });

  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const settings = resolveSettings({ apiKey: 'k' }, {});
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => createFakeSdk().FakeBrowser,
    });
    const tool = buildBrowserTool({ manager, settings, ctx: createFakeContext() });
    await assert.rejects(
      run(tool, { action: 'navigate', url: 'https://example.com' }),
      /set DSH_AGENTARTS_BROWSER_NAME/,
    );

    const noKeySettings = resolveSettings({ browserName: 'web-test' }, {});
    const noKeyManager = new BrowserSessionManager({
      settings: noKeySettings,
      loadBrowserClass: async () => createFakeSdk().FakeBrowser,
    });
    const noKeyTool = buildBrowserTool({
      manager: noKeyManager,
      settings: noKeySettings,
      ctx: createFakeContext(),
    });
    await assert.rejects(
      run(noKeyTool, { action: 'navigate', url: 'https://example.com' }),
      /set DSH_AGENTARTS_BROWSER_API_KEY/,
    );
  });
});

test('browser tool: the SDK credential error is passed through, not rewritten', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: undefined, HUAWEICLOUD_SDK_SK: undefined }, async () => {
    const credentialError = Object.assign(
      new Error(
        'Tools API Error: Unexpected error: CredentialError: Authentication failed: '
          + 'Could not find valid credentials. Please configure one of the following:\n'
          + '1. AK/SK Authentication: Set HUAWEICLOUD_SDK_AK, HUAWEICLOUD_SDK_SK\n'
          + '2. OIDC Token: Set HUAWEICLOUD_SDK_IDP_ID, HUAWEICLOUD_SDK_ID_TOKEN_FILE, and HUAWEICLOUD_SDK_PROJECT_ID\n'
          + '3. Metadata: Running on the AgentArts runtime',
      ),
      // The SDK's HTTP client wraps CredentialError; detection is message-based.
      { name: 'ToolsAPIError' },
    );
    class CredentiallessBrowser {
      async listBrowsers() {
        throw credentialError;
      }
    }

    const settings = resolveSettings({ browserName: 'web-test', apiKey: 'k' }, {});
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => CredentiallessBrowser,
    });
    const tool = buildBrowserTool({ manager, settings, ctx: createFakeContext() });
    await assert.rejects(
      run(tool, { action: 'navigate', url: 'https://example.com' }),
      (error) => {
        assert.match(error.message, /Could not find valid credentials/);
        assert.match(error.message, /HUAWEICLOUD_SDK_IDP_ID/);
        assert.doesNotMatch(error.message, /cannot resolve the data-plane endpoint/);
        assert.doesNotMatch(error.message, /rejected the credentials/);
        return true;
      },
    );

    const adminSettings = resolveSettings({ apiKey: 'k' }, {});
    const adminManager = new BrowserSessionManager({
      settings: adminSettings,
      loadBrowserClass: async () => CredentiallessBrowser,
    });
    const admin = buildAdminTool({ manager: adminManager, settings: adminSettings });
    await assert.rejects(
      admin.execute({ action: 'list' }, { agent: { session: { id: 'session-1' } } }),
      /Could not find valid credentials/,
    );
  });
});

test('admin tool: lists resources, guards destructive actions and creates with auth', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, adminTool } = createHarness();
    const list = await run(adminTool, { action: 'list' });
    assert.match(list.text, /1 of 1 browser resources/);
    assert.match(list.text, /web-test \(11111111-2222-3333-4444-555555555555\)/);

    const profiles = await run(adminTool, { action: 'profiles' });
    assert.match(profiles.text, /1 of 1 browser profiles/);

    await assert.rejects(
      run(adminTool, { action: 'delete', browserId: '11111111-2222-3333-4444-555555555555' }),
      /pass confirm=true/,
    );
    const deleted = await run(adminTool, {
      action: 'delete',
      browserId: '11111111-2222-3333-4444-555555555555',
      confirm: true,
    });
    assert.match(deleted.text, /Deleted browser resource/);
    assert.equal(sdk.calls.deleted, '11111111-2222-3333-4444-555555555555');

    await assert.rejects(
      run(adminTool, { action: 'create', name: 'new-browser' }),
      /requires apiKeyName/,
    );
    const created = await run(adminTool, {
      action: 'create',
      name: 'new-browser',
      apiKeyName: 'cred-1',
    });
    assert.match(created.text, /Browser resource requested/);
    assert.deepEqual(sdk.calls.created[0], {
      browserName: 'new-browser',
      authType: 'API_KEY',
      apiKeyName: 'cred-1',
    });

    await assert.rejects(run(adminTool, { action: 'delete_profile', profileId: 'p' }), /confirm=true/);
    await assert.rejects(run(adminTool, { action: 'nope' }), /unknown action "nope"/);
  });
});

test('sdk loader: a missing build is a recoverable, actionable error', async () => {
  const directory = mkdtempSync(path.join(tmpdir(), 'agentarts-sdk-'));
  try {
    const load = createBrowserClassLoader({ sdkPath: directory });
    await assert.rejects(load(), (error) => {
      assert.equal(error.code, SDK_UNAVAILABLE);
      assert.match(error.message, /does not contain a built AgentArts SDK/);
      return true;
    });

    const importer = createBrowserClassLoader({ importer: async () => ({}) });
    await assert.rejects(importer(), /no Browser export/);
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test('sdk loader: resolves the real built SDK from the sibling checkout', async () => {
  const packageDir = path.resolve(
    import.meta.dirname,
    '..',
    '..',
    '..',
    '..',
    'agentarts-sdk-js',
    'packages',
    'agentarts-sdk',
  );
  if (resolveSdkEntry(packageDir) === null) {
    // The SDK is an optional local build; without it the fallback path is tested above.
    return;
  }
  const load = createBrowserClassLoader({ sdkPath: packageDir });
  const Browser = await load();
  assert.equal(typeof Browser, 'function');
  assert.equal(Browser.name, 'Browser');
  assert.equal(browserClassOf({ Browser }), Browser);
});

test('sdk loader: sdkModule injection wins and is validated', async () => {
  const { FakeBrowser } = createFakeSdk();
  const load = createBrowserClassLoader({ sdkModule: { Browser: FakeBrowser } });
  assert.equal(await load(), FakeBrowser);

  const broken = createBrowserClassLoader({ sdkModule: { nope: true } });
  await assert.rejects(broken(), /does not export a Browser class/);
});

test('settings: the environment wins over the row, values are normalized', () => {
  const env = {
    DSH_AGENTARTS_BROWSER_NAME: 'env-browser',
    DSH_AGENTARTS_BROWSER_AUTH_TYPE: 'IAM',
    DSH_AGENTARTS_BROWSER_SESSION_TIMEOUT: '120',
    DSH_AGENTARTS_BROWSER_ALLOWED_DOMAINS: 'example.com, *.example.org',
    DSH_AGENTARTS_BROWSER_BLOCKED_DOMAINS: 'evil.example',
    DSH_AGENTARTS_BROWSER_VERIFY_SSL: 'false',
    HUAWEICLOUD_SDK_BROWSER_API_KEY: 'browser-key',
    HUAWEICLOUD_SDK_REGION: 'cn-southwest-2',
    DSH_AGENTARTS_BROWSER_DEBUG: '1',
  };
  const settings = resolveSettings({ browserName: 'config-browser' }, env);
  assert.equal(settings.browserName, 'env-browser');
  assert.equal(settings.authType, 'IAM');
  assert.equal(settings.region, 'cn-southwest-2');
  assert.equal(settings.sessionTimeout, 120);
  assert.deepEqual(settings.allowedDomains, ['example.com', '*.example.org']);
  assert.equal(settings.blockedDomains, null, 'blocked domains yield to allowed domains');
  assert.equal(settings.verifySsl, false);
  assert.equal(settings.apiKey, 'browser-key');
  assert.equal(settings.debug, true);
  assert.ok(settings.warnings.some((warning) => /mutually exclusive/.test(warning)));

  const rowFallback = resolveSettings({ browserName: 'config-browser' }, {});
  assert.equal(rowFallback.browserName, 'config-browser');
  assert.equal(rowFallback.authType, 'API_KEY');

  const fallback = resolveSettings({ authType: 'OAUTH' }, {});
  assert.equal(fallback.authType, 'API_KEY');
  assert.ok(fallback.warnings.some((warning) => /unknown authType/.test(warning)));
  assert.equal(fallback.sessionTimeout, 900);
  assert.equal(fallback.idleTtlMs, 900_000);
  assert.equal(fallback.maxTextBytes, 16_000);
  assert.deepEqual(parseList(' a , b ,, a '), ['a', 'b']);
  assert.equal(parseVerifySsl('/etc/ca.pem'), '/etc/ca.pem');
  assert.equal(parseVerifySsl(undefined), true);
});

test('settings: enabled auto follows the configured resource', () => {
  const inert = resolveSettings({}, {});
  assert.equal(inert.enabled, 'auto');
  assert.deepEqual(activationOf(inert).active, false);
  assert.match(activationOf(inert).reason, /DSH_AGENTARTS_BROWSER_NAME/);

  assert.deepEqual(activationOf(resolveSettings({ browserName: 'web-test' }, {})).active, true);
  assert.deepEqual(activationOf(resolveSettings({}, { DSH_AGENTARTS_BROWSER_NAME: 'web-test' })).active, true);
  assert.deepEqual(activationOf(resolveSettings({ enabled: true }, {})).active, true);
  assert.deepEqual(activationOf(resolveSettings({ enabled: false, browserName: 'web-test' }, {})).active, false);
  assert.deepEqual(
    activationOf(resolveSettings({ browserName: 'web-test' }, { DSH_AGENTARTS_BROWSER_ENABLED: 'off' })).active,
    false,
  );
  assert.equal(resolveSettings({ enabled: 'maybe' }, {}).enabled, 'auto');
});

test('session manager: idle sessions are stopped and unload releases the rest', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    let clock = 1_000_000;
    const { FakeBrowser, calls } = createFakeSdk();
    const settings = resolveSettings({ browserName: 'web-test', apiKey: 'k', idleTtlMs: 60_000 }, {});
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => FakeBrowser,
      now: () => clock,
    });
    await manager.invoke('session-a', 'navigate', { url: 'https://example.com' });
    await manager.invoke('session-b', 'navigate', { url: 'https://example.com' });
    assert.equal(manager.sessions.size, 2);

    clock += 61_000;
    // Keep one conversation active so only the other goes idle.
    await manager.invoke('session-b', 'page', {});
    const stopped = await manager.stopIdleSessions();
    assert.equal(stopped, 1);
    assert.equal(manager.sessions.size, 1);
    assert.equal(calls.stop.length, 1);

    await manager.close();
    assert.equal(manager.sessions.size, 0);
    assert.equal(calls.stop.length, 2);
    assert.equal(sanitizeSessionName('dsh:weird name/1'), 'dsh-weird-name-1');
    assert.equal(sanitizeSessionName('***'), 'dsh-session');
  });
});

test('session manager: unload closes sessions and the idle sweeper', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    let clock = 1_000_000;
    const { FakeBrowser, calls } = createFakeSdk();
    const settings = resolveSettings({ browserName: 'web-test', apiKey: 'k' }, {});
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => FakeBrowser,
      now: () => clock,
    });
    const ctx = createFakeContext({
      logger: { info() {}, warn() {} },
    });
    const browserTool = buildBrowserTool({ manager, settings, ctx });
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });

    const stopSweeper = manager.startIdleSweeper(60_000);
    assert.ok(manager.timer !== null);
    await stopSweeper();
    assert.equal(manager.timer, null);
    assert.equal(calls.stop.length, 1, 'the sandbox was released');
    clock += 1;
  });
});

test('session manager: an idle sweep never stops a session used while it was stopping another', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    let clock = 1_000_000;
    const { FakeBrowser, calls } = createFakeSdk();
    const settings = resolveSettings(
      { browserName: 'web-test', apiKey: 'k', dataEndpoint: 'https://gw.example', idleTtlMs: 60_000 },
      {},
    );
    const manager = new BrowserSessionManager({
      settings,
      loadBrowserClass: async () => FakeBrowser,
      now: () => clock,
    });
    await manager.invoke('session-a', 'navigate', { url: 'https://a.example' });
    await manager.invoke('session-b', 'navigate', { url: 'https://b.example' });
    clock += 61_000;

    // Hold the first session's stop open, so the sweep is still inside it when
    // the second conversation is used again.
    let releaseFirstStop;
    const firstStopGate = new Promise((resolve) => {
      releaseFirstStop = resolve;
    });
    const recordA = manager.sessions.get('session-a');
    const originalStop = recordA.client.stopSession.bind(recordA.client);
    recordA.client.stopSession = async (...args) => {
      await firstStopGate;
      return originalStop(...args);
    };

    const sweeping = manager.stopIdleSessions();
    await new Promise((resolve) => setImmediate(resolve));
    await manager.invoke('session-b', 'page', {});
    releaseFirstStop();
    const stopped = await sweeping;

    assert.equal(stopped, 1);
    assert.equal(manager.sessions.has('session-a'), false);
    assert.equal(manager.sessions.has('session-b'), true, 'the freshly used session survived');
    assert.equal(calls.stop.length, 1, 'only the actually idle sandbox was released');
    await manager.close();
  });
});

test('session manager: calls racing unload never create an unmanaged sandbox', async () => {
  await withEnv({ HUAWEICLOUD_SDK_AK: 'ak', HUAWEICLOUD_SDK_SK: 'sk' }, async () => {
    const { sdk, browserTool, manager } = createHarness({ dataEndpoint: 'https://gw.example' });
    await run(browserTool, { action: 'navigate', url: 'https://example.com' });
    assert.equal(sdk.calls.start.length, 1);

    await manager.close();
    await assert.rejects(
      run(browserTool, { action: 'navigate', url: 'https://example.com' }),
      /was unloaded; resend the request once it is mounted again/,
    );
    await assert.rejects(run(browserTool, { action: 'start' }), /was unloaded/);
    await assert.rejects(manager.start('another-session'), /was unloaded/);
    await assert.rejects(manager.invoke('another-session', 'navigate', {}), /was unloaded/);

    assert.equal(sdk.calls.start.length, 1, 'no sandbox was created after unload');
    assert.equal(manager.sessions.size, 0);
  });
});

test('format helpers: image decoding, redaction and truncation', () => {
  const image = extractScreenshotImage({ result: { image: `data:image/png;base64,${PNG_BASE64}` } });
  assert.equal(image.mediaType, 'image/png');
  assert.equal(image.data.length, Buffer.from(PNG_BASE64, 'base64').length);
  assert.equal(extractScreenshotImage({ data: 'not-an-image' }), null);
  assert.equal(extractScreenshotImage({ data: 'QUJD' }), null, 'too short to be an image');

  const redacted = redactBinary({ data: paddedPngBase64(2_000), keep: 'text' });
  assert.match(String(redacted.data), /encoded image omitted/);
  assert.equal(redacted.keep, 'text');

  const long = 'a'.repeat(200);
  assert.match(truncate(long, 50), /truncated at 50 bytes/);
  assert.match(summarize({ a: 1 }, 1024), /"a": 1/);

  assert.match(
    formatTabList(
      {
        result: {
          is_error: false,
          structured_content: {
            tabs: {
              0: { tab_id: 't1', title: 'A', url: 'https://a', active: true },
              1: { tab_id: 't2', title: 'B', url: 'https://b', active: false },
            },
          },
        },
      },
      4096,
    ),
    /\* t1 A — https:\/\/a/,
  );
});
