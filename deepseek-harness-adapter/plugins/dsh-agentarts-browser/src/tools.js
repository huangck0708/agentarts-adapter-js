/**
 * Tool definitions for the AgentArts browser.
 *
 * Two tools, split by what the model needs to reason about:
 * - `agentarts_browser` drives one managed cloud browser (session, input, pages,
 *   screenshots) and maps one-to-one onto `Browser` methods in
 *   `@huaweicloud/agentarts-sdk/sdk/tools/browser`; and
 * - `agentarts_browser_admin` manages browser resources and saved profiles.
 *
 * Actions are exclusive: a click must not run beside a navigation of the same
 * browser, so neither tool declares `isConcurrencySafe` — the manager serializes
 * per Agent session instead.
 *
 * Screenshots return a real image block through the attachment service, and
 * degrade to a workspace file for text-only model routes or profiles without an
 * attachment store, so a page can always be inspected somehow.
 *
 * @module dsh-agentarts-browser/tools
 */

import path from 'node:path';
import { mkdirSync, writeFileSync } from 'node:fs';

import {
  extractImageUrl,
  extractScreenshotImage,
  formatError,
  formatPageInfo,
  formatResourceList,
  formatSessionStarted,
  formatSessionStatus,
  formatTabList,
  landingUrl,
  summarize,
} from './format.js';

/** Key used when a tool runs outside an Agent session (tests, one-shot calls). */
export const FALLBACK_SESSION_KEY = 'default';

/** Text and an optional image are the only model-facing shapes this plugin returns. */
export const OUTPUT_SCHEMA = {
  type: 'object',
  additionalProperties: false,
  properties: {
    text: { type: 'string' },
    image: {
      type: 'object',
      additionalProperties: false,
      properties: {
        attachmentId: { type: 'string' },
        mediaType: {
          type: 'string',
          enum: ['image/png', 'image/jpeg', 'image/webp', 'image/gif'],
        },
        bytes: { type: 'integer' },
        width: { type: 'integer' },
        height: { type: 'integer' },
        name: { type: 'string' },
      },
      required: ['attachmentId', 'mediaType', 'bytes', 'width', 'height'],
    },
  },
  required: ['text'],
};

/**
 * Render a tool value into model-facing content blocks.
 *
 * @param {unknown} _args
 * @param {any} value
 * @returns {any[]}
 */
export function renderResult(_args, value) {
  const record = value !== null && typeof value === 'object' ? value : {};
  /** @type {any[]} */
  const blocks = [{ type: 'text', text: String(record.text ?? '') }];
  const image = record.image;
  if (
    image !== null &&
    typeof image === 'object' &&
    typeof image.attachmentId === 'string' &&
    image.attachmentId !== ''
  ) {
    blocks.push({
      type: 'image',
      attachment: {
        attachmentId: image.attachmentId,
        mediaType: image.mediaType,
        bytes: image.bytes,
        width: image.width,
        height: image.height,
        ...(typeof image.name === 'string' && image.name !== '' ? { name: image.name } : {}),
      },
    });
  }
  return blocks;
}

/**
 * The per-conversation session key: the DSH Agent session id.
 *
 * @param {any} exec
 * @returns {string}
 */
export function sessionKeyOf(exec) {
  const id = exec?.agent?.session?.id;
  return typeof id === 'string' && id !== '' ? id : FALLBACK_SESSION_KEY;
}

/**
 * @param {string} message
 * @returns {never}
 */
function fail(message) {
  throw new Error(message);
}

/**
 * @param {any} args
 * @param {string} name
 * @param {string} hint
 * @returns {string}
 */
function requireString(args, name, hint) {
  const value = args?.[name];
  if (typeof value !== 'string' || value.trim() === '') {
    fail(`${name} is required: ${hint}`);
  }
  return value.trim();
}

/**
 * @param {any} args
 * @param {string} name
 * @returns {string | undefined}
 */
function optionalString(args, name) {
  const value = args?.[name];
  return typeof value === 'string' && value.trim() !== '' ? value.trim() : undefined;
}

/**
 * @param {any} args
 * @param {string} name
 * @param {{ min?: number, max?: number }} [range]
 * @returns {number}
 */
function requireNumber(args, name, range = {}) {
  const value = args?.[name];
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    fail(`${name} is required and must be a number (CSS pixels of the current viewport)`);
  }
  const { min = 0, max = Number.MAX_SAFE_INTEGER } = range;
  if (value < min || value > max) {
    fail(`${name} must be between ${min} and ${max}, received ${value}`);
  }
  return value;
}

/**
 * @param {any} args
 * @param {string} name
 * @param {number} fallback
 * @param {{ min?: number, max?: number }} [range]
 * @returns {number}
 */
function optionalInteger(args, name, fallback, range = {}) {
  const value = args?.[name];
  if (value === undefined || value === null) {
    return fallback;
  }
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    fail(`${name} must be a number`);
  }
  const { min = 1, max = 100 } = range;
  if (value < min || value > max) {
    fail(`${name} must be between ${min} and ${max}, received ${value}`);
  }
  return Math.trunc(value);
}

/**
 * @param {any} args
 * @param {string} name
 * @param {number} fallback
 * @param {{ min?: number, max?: number }} [range]
 * @returns {number}
 */
function optionalNumber(args, name, fallback, range = {}) {
  const value = args?.[name];
  if (value === undefined || value === null) {
    return fallback;
  }
  if (typeof value !== 'number' || !Number.isFinite(value)) {
    fail(`${name} must be a number`);
  }
  const { min = -100_000, max = 100_000 } = range;
  if (value < min || value > max) {
    fail(`${name} must be between ${min} and ${max}, received ${value}`);
  }
  return value;
}

/**
 * @param {any} args
 * @param {string} name
 * @param {boolean} fallback
 * @returns {boolean}
 */
function optionalBoolean(args, name, fallback) {
  const value = args?.[name];
  if (typeof value === 'boolean') {
    return value;
  }
  if (value === undefined || value === null) {
    return fallback;
  }
  fail(`${name} must be true or false`);
}

/**
 * @param {any} args
 * @param {string} name
 * @param {readonly string[]} allowed
 * @param {string} fallback
 * @returns {string}
 */
function optionalEnum(args, name, allowed, fallback) {
  const value = args?.[name];
  if (value === undefined || value === null || value === '') {
    return fallback;
  }
  const text = String(value).trim().toLowerCase();
  if (!allowed.includes(text)) {
    fail(`${name} must be one of ${allowed.join(', ')}, received "${value}"`);
  }
  return text;
}

/**
 * @param {any} args
 * @param {string} name
 * @param {{ min?: number, max?: number }} [range]
 * @returns {string[] | undefined}
 */
function optionalStringList(args, name, range = {}) {
  const value = args?.[name];
  if (value === undefined || value === null) {
    return undefined;
  }
  if (!Array.isArray(value) || value.length === 0) {
    fail(`${name} must be a non-empty array of strings`);
  }
  const { min = 1, max = 5 } = range;
  if (value.length < min || value.length > max) {
    fail(`${name} must contain ${min} to ${max} items, received ${value.length}`);
  }
  return value.map((entry) => String(entry));
}

/**
 * Require an absolute `http(s)` URL.
 *
 * The cloud sandbox is meant to visit web pages: `file://` would read the
 * sandbox's own filesystem, and `data:` / `javascript:` only produce opaque
 * service errors, so both are rejected here where the message explains itself.
 *
 * @param {any} args
 * @param {string} name
 * @param {string} hint
 * @returns {string}
 */
function requireHttpUrl(args, name, hint) {
  const value = requireString(args, name, hint);
  let parsed;
  try {
    parsed = new URL(value);
  } catch {
    fail(`${name} must be an absolute http(s) URL, received "${value}"`);
  }
  if (parsed.protocol !== 'http:' && parsed.protocol !== 'https:') {
    fail(`${name} must use http or https, received "${parsed.protocol}"`);
  }
  return value;
}

/**
 * The sandbox's working directory, when the profile mounts that service.
 *
 * @param {any} ctx
 * @param {any} exec
 * @returns {Promise<string>}
 */
export async function resolveWorkingDirectory(ctx, exec) {
  try {
    const service = typeof ctx?.get === 'function' ? ctx.get('workingDirectory') : undefined;
    if (
      service !== undefined &&
      service !== null &&
      typeof service.ensure === 'function' &&
      exec?.agent !== undefined
    ) {
      const cwd = await service.ensure(exec.agent, exec.signal);
      if (typeof cwd === 'string' && cwd !== '') {
        return cwd;
      }
    }
  } catch {
    // Fall through to the process directory.
  }
  return process.cwd();
}

/**
 * Whether the calling route can consume an image result.
 *
 * `true` and `false` are authoritative; `null` means the route could not be
 * resolved, in which case the image is returned anyway.
 *
 * @param {any} ctx
 * @param {any} exec
 * @returns {Promise<boolean | null>}
 */
export async function routeAcceptsImages(ctx, exec) {
  try {
    const llm = typeof ctx?.get === 'function' ? ctx.get('llm') : undefined;
    const agent = exec?.agent;
    const routed =
      typeof agent?.session?.requestHeader === 'function'
        ? agent.session.requestHeader()?.config
        : undefined;
    const provider = routed?.provider ?? agent?.options?.provider;
    const model = routed?.model ?? agent?.options?.model;
    if (
      llm === undefined ||
      llm === null ||
      typeof llm.resolveModelInfo !== 'function' ||
      provider === undefined ||
      model === undefined
    ) {
      return null;
    }
    const info = await llm.resolveModelInfo(provider, model, exec?.signal);
    const modalities = info?.inputModalities;
    return Array.isArray(modalities) ? modalities.includes('image') : null;
  } catch {
    return null;
  }
}

/**
 * Persist screenshot bytes as a durable image attachment so the model can see it.
 *
 * @param {any} ctx
 * @param {{ data: Buffer, mediaType: string }} image
 * @param {string} name
 * @returns {Promise<{ image: Record<string, any> | null, error: string | null }>}
 */
export async function storeScreenshot(ctx, image, name) {
  let attachments;
  try {
    attachments = typeof ctx?.get === 'function' ? ctx.get('attachments') : undefined;
  } catch {
    attachments = undefined;
  }
  if (
    attachments === undefined ||
    attachments === null ||
    typeof attachments.saveImage !== 'function'
  ) {
    return { image: null, error: 'no attachment service is mounted' };
  }
  try {
    const ref = await attachments.saveImage({
      data: image.data,
      mediaType: image.mediaType,
      name,
    });
    if (ref === null || typeof ref !== 'object' || typeof ref.attachmentId !== 'string') {
      return { image: null, error: 'the attachment service returned no image reference' };
    }
    return {
      image: {
        attachmentId: ref.attachmentId,
        mediaType: typeof ref.mediaType === 'string' ? ref.mediaType : image.mediaType,
        bytes: typeof ref.bytes === 'number' ? ref.bytes : image.data.length,
        width: typeof ref.width === 'number' ? ref.width : 0,
        height: typeof ref.height === 'number' ? ref.height : 0,
        ...(typeof ref.name === 'string' && ref.name !== '' ? { name: ref.name } : {}),
      },
      error: null,
    };
  } catch (error) {
    return { image: null, error: formatError(error) };
  }
}

/**
 * Fallback for deployments without an attachment store: keep the bytes in a
 * workspace file the model can open with `read_image`.
 *
 * @param {any} ctx
 * @param {any} exec
 * @param {{ data: Buffer, mediaType: string }} image
 * @param {Record<string, any>} settings
 * @returns {Promise<string>}
 */
export async function writeScreenshotFile(ctx, exec, image, settings) {
  const extension = image.mediaType === 'image/jpeg' ? 'jpg' : image.mediaType.split('/')[1];
  const directory =
    settings.screenshotDir ?? path.join(await resolveWorkingDirectory(ctx, exec), '.agentarts-browser');
  mkdirSync(directory, { recursive: true });
  const stamp = new Date().toISOString().replace(/[:.]/gu, '-');
  const file = path.join(directory, `screenshot-${stamp}.${extension}`);
  writeFileSync(file, image.data);
  return file;
}

/**
 * The model-facing browser tool.
 *
 * @param {{
 *   manager: any,
 *   settings: Record<string, any>,
 *   ctx: any,
 * }} options
 * @returns {Record<string, any>}
 */
export function buildBrowserTool(options) {
  const { manager, settings, ctx } = options;

  /**
   * @param {any} args
   * @param {any} exec
   * @param {string} key
   * @returns {Promise<Record<string, any>>}
   */
  async function runScreenshot(args, exec, key) {
    const format = optionalEnum(args, 'format', ['png', 'jpeg'], 'jpeg');
    const quality = optionalInteger(args, 'quality', 80, { min: 1, max: 100 });
    const fullPage = optionalBoolean(args, 'fullPage', false);
    const raw = await manager.invoke(
      key,
      'screenshot',
      { format, quality, full_page: fullPage },
      { browserName: optionalString(args, 'browser') },
    );

    const decoded = extractScreenshotImage(raw);
    if (decoded !== null) {
      if (decoded.data.length > settings.maxScreenshotBytes) {
        return {
          text:
            `Screenshot captured but it is ${decoded.data.length} bytes, above the `
            + `${settings.maxScreenshotBytes}-byte cap. Retake it with quality=40 or format=jpeg, `
            + 'or use action=page for a text description.',
        };
      }
      // A text-only model route cannot receive the image block; keep the bytes
      // where a human can open them instead of breaking the model request.
      if ((await routeAcceptsImages(ctx, exec)) === false) {
        const file = await writeScreenshotFile(ctx, exec, decoded, settings);
        return {
          text:
            `Screenshot saved to ${file}. The current model route does not accept images, `
            + 'so it is returned as a file rather than as an image.',
        };
      }
      const stored = await storeScreenshot(
        ctx,
        decoded,
        `agentarts-browser-${format}.${format === 'jpeg' ? 'jpg' : format}`,
      );
      if (stored.image !== null) {
        const size =
          stored.image.width > 0 && stored.image.height > 0
            ? `${stored.image.width}x${stored.image.height} px`
            : `${decoded.data.length} bytes`;
        return {
          text:
            `Screenshot of the current viewport (${stored.image.mediaType}, ${size}). `
            + 'Coordinates for action=click are CSS pixels of this image.',
          image: stored.image,
        };
      }
      const file = await writeScreenshotFile(ctx, exec, decoded, settings);
      const reason = stored.error === null ? '' : ` (${stored.error})`;
      return {
        text: `Screenshot saved to ${file}${reason}. Read it with the read_image tool to see the page.`,
      };
    }

    const url = extractImageUrl(raw);
    if (url !== null) {
      return { text: `The service returned a screenshot link instead of bytes: ${url}` };
    }
    return {
      text:
        'The screenshot response did not contain image bytes this plugin recognizes. '
        + `Raw response:\n${summarize(raw, settings.maxTextBytes)}`,
    };
  }

  /**
   * @param {any} args
   * @param {any} exec
   * @returns {Promise<Record<string, any>>}
   */
  async function execute(args, exec) {
    const action = typeof args?.action === 'string' ? args.action.trim().toLowerCase() : '';
    if (action === '') {
      fail('action is required; see the tool description for the supported values');
    }
    const key = sessionKeyOf(exec);
    const browserName = optionalString(args, 'browser');
    const maxBytes = settings.maxTextBytes;

    /**
     * @param {string} type
     * @param {Record<string, any>} payload
     * @returns {Promise<Record<string, any>>}
     */
    const invoke = (type, payload) => manager.invoke(key, type, payload, { browserName });

    switch (action) {
      case 'start': {
        const timeout = optionalInteger(args, 'timeout', settings.sessionTimeout, {
          min: 60,
          max: 24 * 60 * 60,
        });
        const result = await manager.start(key, { browserName, sessionTimeout: timeout });
        return {
          text:
            result.reused === true
              ? `A browser session is already running: browser=${result.browser_name} `
                + `session=${result.session_id}.`
              : formatSessionStarted(result),
        };
      }
      case 'stop': {
        const stopped = await manager.stop(key);
        return {
          text: stopped
            ? 'Browser session stopped and its cloud sandbox released.'
            : 'No browser session was running for this conversation.',
        };
      }
      case 'status': {
        const current = await manager.status(key);
        if (current === null) {
          return {
            text:
              'No browser session is running for this conversation. '
              + 'Any action that needs a page starts one automatically.',
          };
        }
        return {
          text: formatSessionStatus(current.result, maxBytes, {
            browserName: current.record.browserName,
            sessionId: current.record.sessionId,
            startedAt: current.record.startedAt,
          }),
        };
      }
      case 'navigate': {
        const url = requireHttpUrl(args, 'url', 'the absolute http(s) URL to open');
        const raw = await invoke('navigate', { url });
        const landed = landingUrl(raw);
        return {
          text:
            landed !== null && landed !== url
              ? `Navigated to ${url}. The page landed on ${landed}.`
              : `Navigated to ${url}.`,
        };
      }
      case 'click': {
        const x = requireNumber(args, 'x');
        const y = requireNumber(args, 'y');
        const button = optionalEnum(args, 'button', ['left', 'right', 'middle'], 'left');
        const clickCount = optionalInteger(args, 'clickCount', 1, { min: 1, max: 3 });
        await invoke('mouse_click', { x, y, button, click_count: clickCount });
        return {
          text:
            `Clicked ${button} button at (${x}, ${y})`
            + `${clickCount > 1 ? ` ${clickCount} times` : ''}.`,
        };
      }
      case 'move': {
        const x = requireNumber(args, 'x');
        const y = requireNumber(args, 'y');
        await invoke('mouse_move', { x, y });
        return { text: `Moved the pointer to (${x}, ${y}).` };
      }
      case 'drag': {
        const startX = requireNumber(args, 'startX');
        const startY = requireNumber(args, 'startY');
        const endX = requireNumber(args, 'endX');
        const endY = requireNumber(args, 'endY');
        const button = optionalEnum(args, 'button', ['left', 'right', 'middle'], 'left');
        await invoke('mouse_drag', {
          start_x: startX,
          start_y: startY,
          end_x: endX,
          end_y: endY,
          button,
        });
        return {
          text: `Dragged with the ${button} button from (${startX}, ${startY}) to (${endX}, ${endY}).`,
        };
      }
      case 'scroll': {
        const x = requireNumber(args, 'x');
        const y = requireNumber(args, 'y');
        const deltaX = optionalNumber(args, 'deltaX', 0, { min: -20_000, max: 20_000 });
        const deltaY = optionalNumber(args, 'deltaY', 0, { min: -20_000, max: 20_000 });
        if (deltaX === 0 && deltaY === 0) {
          fail('scroll needs a non-zero deltaY (positive scrolls down) or deltaX');
        }
        const payload = { x, y };
        if (deltaX !== 0) {
          payload.delta_x = deltaX;
        }
        if (deltaY !== 0) {
          payload.delta_y = deltaY;
        }
        await invoke('mouse_scroll', payload);
        return { text: `Scrolled by (${deltaX}, ${deltaY}) at (${x}, ${y}).` };
      }
      case 'key': {
        const keyName = requireString(args, 'key', 'a key name such as Enter, Tab, Escape or a');
        const presses = optionalInteger(args, 'presses', 1, { min: 1, max: 100 });
        await invoke('key_press', { key: keyName, presses });
        return { text: `Pressed ${keyName}${presses > 1 ? ` ${presses} times` : ''}.` };
      }
      case 'type': {
        const value = args?.text;
        if (typeof value !== 'string' || value === '') {
          fail('type requires text: the string to type into the focused element');
        }
        await invoke('key_type', { text: value });
        return { text: `Typed ${value.length} character${value.length === 1 ? '' : 's'}.` };
      }
      case 'shortcut': {
        const keys = optionalStringList(args, 'keys', { min: 1, max: 5 });
        if (keys === undefined) {
          fail('shortcut requires keys: an array of 1 to 5 key names, such as ["Control", "c"]');
        }
        await invoke('key_shortcut', { keys });
        return { text: `Pressed ${keys.join('+')}.` };
      }
      case 'back': {
        const raw = await invoke('go_back', {});
        const landed = landingUrl(raw);
        return { text: `Went back.${landed === null ? '' : ` Now at ${landed}.`}` };
      }
      case 'forward': {
        const raw = await invoke('go_forward', {});
        const landed = landingUrl(raw);
        return { text: `Went forward.${landed === null ? '' : ` Now at ${landed}.`}` };
      }
      case 'refresh': {
        await invoke('refresh', {});
        return { text: 'Reloaded the current page.' };
      }
      case 'page': {
        const raw = await invoke('get_page_info', {});
        return { text: formatPageInfo(raw, maxBytes) };
      }
      case 'screenshot': {
        return runScreenshot(args, exec, key);
      }
      case 'wait': {
        const duration = optionalNumber(args, 'duration', 1, { min: 0.1, max: 30 });
        await invoke('wait', { duration });
        return { text: `Waited ${duration}s.` };
      }
      case 'tabs': {
        const raw = await invoke('list_tabs', {});
        return { text: formatTabList(raw, maxBytes) };
      }
      case 'switch_tab': {
        const tabId = requireString(args, 'tabId', 'the tab id reported by action=tabs');
        await invoke('switch_tab', { tab_id: tabId });
        return { text: `Switched to tab ${tabId}.` };
      }
      case 'close_tab': {
        const tabId = optionalString(args, 'tabId');
        const payload = {};
        if (tabId !== undefined) {
          payload.tab_id = tabId;
        }
        await invoke('close_tab', payload);
        return { text: tabId === undefined ? 'Closed the current tab.' : `Closed tab ${tabId}.` };
      }
      case 'new_tab': {
        const url =
          optionalString(args, 'url') === undefined
            ? undefined
            : requireHttpUrl(args, 'url', 'an absolute http(s) URL, or omit it for a blank tab');
        const payload = {};
        if (url !== undefined) {
          payload.url = url;
        }
        await invoke('new_tab', payload);
        return { text: url === undefined ? 'Opened a new blank tab.' : `Opened ${url} in a new tab.` };
      }
      case 'take_control': {
        const clientToken = optionalString(args, 'clientToken');
        const record = await manager.ensure(key, { browserName });
        await record.client.takeControl(clientToken ?? null, settings.apiKey ?? null);
        return {
          text:
            'Automation paused: the session now accepts human input from the AgentArts '
            + 'console live view. Call action=release_control to resume automation.',
        };
      }
      case 'release_control': {
        const clientToken = optionalString(args, 'clientToken');
        const record = await manager.ensure(key, { browserName });
        await record.client.releaseControl(clientToken ?? null, settings.apiKey ?? null);
        return { text: 'Automation resumed on the browser session.' };
      }
      case 'save_profile': {
        const profileId = requireString(
          args,
          'profileId',
          'the saved-profile id from agentarts_browser_admin',
        );
        const record = await manager.ensure(key, { browserName });
        await record.client.saveProfile(profileId, settings.apiKey ?? null);
        return {
          text: `Saved cookies and storage of the current session into profile ${profileId}.`,
        };
      }
      default:
        fail(
          `unknown action "${action}". Supported actions: start, stop, status, navigate, click, `
            + 'move, drag, scroll, key, type, shortcut, back, forward, refresh, page, screenshot, '
            + 'wait, tabs, switch_tab, close_tab, new_tab, take_control, release_control, save_profile.',
        );
    }
  }

  return {
    name: 'agentarts_browser',
    description:
      'Operate a Huawei Cloud AgentArts cloud browser sandbox: open pages, inspect them, click, '
      + 'type, scroll and take screenshots. '
      + 'A session starts automatically on the first action and is reused for later actions in this '
      + 'conversation, so cookies and tabs persist until action=stop or about 15 idle minutes. '
      + 'Coordinates are CSS pixels with (0, 0) at the top-left of the current viewport; call '
      + 'action=page or action=screenshot before clicking to see what is on screen. '
      + 'Screenshots return the image itself when the model accepts images.',
    parameters: {
      type: 'object',
      additionalProperties: false,
      properties: {
        action: {
          type: 'string',
          enum: [
            'start',
            'stop',
            'status',
            'navigate',
            'click',
            'move',
            'drag',
            'scroll',
            'key',
            'type',
            'shortcut',
            'back',
            'forward',
            'refresh',
            'page',
            'screenshot',
            'wait',
            'tabs',
            'switch_tab',
            'close_tab',
            'new_tab',
            'take_control',
            'release_control',
            'save_profile',
          ],
          description:
            'start/stop/status manage the session; page, tabs and screenshot observe; the rest '
            + 'act on the page. page returns the URL, title and active tab, tabs lists open tabs, '
            + 'screenshot captures the viewport, wait pauses before the page settles, and '
            + 'take_control/release_control hand the live session to or from a human operator.',
        },
        url: {
          type: 'string',
          description: 'navigate/new_tab: absolute http(s) URL. new_tab opens a blank tab when omitted.',
        },
        x: {
          type: 'number',
          description: 'click/move/scroll/drag: CSS pixel x of the target point.',
        },
        y: {
          type: 'number',
          description: 'click/move/scroll/drag: CSS pixel y of the target point.',
        },
        startX: { type: 'number', description: 'drag: x where the drag begins.' },
        startY: { type: 'number', description: 'drag: y where the drag begins.' },
        endX: { type: 'number', description: 'drag: x where the drag ends.' },
        endY: { type: 'number', description: 'drag: y where the drag ends.' },
        button: {
          type: 'string',
          enum: ['left', 'right', 'middle'],
          description: 'click/drag: mouse button. Defaults to left.',
        },
        clickCount: {
          type: 'integer',
          description: 'click: number of clicks at the point, 1 to 3. Defaults to 1.',
        },
        deltaX: { type: 'number', description: 'scroll: horizontal pixels; positive scrolls right.' },
        deltaY: {
          type: 'number',
          description:
            'scroll: vertical pixels; positive scrolls down and is required when deltaX is 0.',
        },
        key: {
          type: 'string',
          description: 'key: key name such as Enter, Tab, Escape, ArrowDown or a single character.',
        },
        presses: {
          type: 'integer',
          description: 'key: how many times to press it, 1 to 100. Defaults to 1.',
        },
        text: {
          type: 'string',
          description: 'type: text written into the focused element.',
        },
        keys: {
          type: 'array',
          items: { type: 'string' },
          description: 'shortcut: 1 to 5 key names pressed together, such as ["Control", "c"].',
        },
        tabId: {
          type: 'string',
          description:
            'switch_tab/close_tab: tab id from action=tabs. close_tab closes the current tab when omitted.',
        },
        format: {
          type: 'string',
          enum: ['png', 'jpeg'],
          description: 'screenshot: image format. Defaults to jpeg.',
        },
        quality: {
          type: 'integer',
          description: 'screenshot: JPEG quality 1 to 100, ignored for png. Defaults to 80.',
        },
        fullPage: {
          type: 'boolean',
          description:
            'screenshot: capture the full scrollable page instead of the viewport. Defaults to false.',
        },
        duration: {
          type: 'number',
          description: 'wait: seconds to pause, 0.1 to 30. Defaults to 1.',
        },
        timeout: {
          type: 'integer',
          description: 'start: session timeout in seconds before the service reclaims the sandbox.',
        },
        clientToken: {
          type: 'string',
          description:
            'take_control/release_control: idempotency token; omit unless a retry needs the same operation identity.',
        },
        profileId: {
          type: 'string',
          description:
            "save_profile: saved-profile id that receives this session's cookies and storage.",
        },
        browser: {
          type: 'string',
          description:
            'Browser resource name to use instead of the configured default. Switching names stops the current session.',
        },
      },
      required: ['action'],
    },
    output: { schema: OUTPUT_SCHEMA, render: renderResult },
    execute,
  };
}

/**
 * Manage browser resources and saved profiles (the SDK's control plane).
 *
 * @param {{ manager: any, settings: Record<string, any> }} options
 * @returns {Record<string, any>}
 */
export function buildAdminTool(options) {
  const { manager, settings } = options;
  const maxBytes = settings.maxTextBytes;

  async function execute(args, exec) {
    const action = typeof args?.action === 'string' ? args.action.trim().toLowerCase() : '';
    if (action === '') {
      fail('action is required; see the tool description for the supported values');
    }
    const key = sessionKeyOf(exec);
    const limit = optionalInteger(args, 'limit', 20, { min: 1, max: 100 });
    const offset = optionalInteger(args, 'offset', 0, { min: 0, max: 10_000 });

    switch (action) {
      case 'list': {
        const name = optionalString(args, 'name');
        const result = await manager.withClient(key, (client) =>
          client.listBrowsers(name ?? null, offset, limit, 'created_at', 'desc'),
        );
        return { text: formatResourceList(result, maxBytes, { kind: 'browser resources' }) };
      }
      case 'get': {
        const browserId = requireString(
          args,
          'browserId',
          'the browser resource UUID from action=list',
        );
        const result = await manager.withClient(key, (client) => client.getBrowser(browserId));
        return { text: summarize(result, maxBytes) };
      }
      case 'create': {
        const name = requireString(args, 'name', 'a 2-40 character lowercase name such as my-browser');
        const authType = optionalEnum(args, 'authType', ['api_key', 'iam'], 'api_key');
        const apiKeyName = optionalString(args, 'apiKeyName');
        const description = optionalString(args, 'description');
        if (authType === 'api_key' && apiKeyName === undefined) {
          fail(
            'create with authType=api_key requires apiKeyName: the API key credential the browser authenticates with',
          );
        }
        const result = await manager.withClient(key, (client) =>
          client.createBrowser(
            name,
            authType === 'iam' ? 'IAM' : 'API_KEY',
            apiKeyName ?? null,
            description ?? null,
          ),
        );
        return { text: `Browser resource requested.\n${summarize(result, maxBytes)}` };
      }
      case 'delete': {
        const browserId = requireString(
          args,
          'browserId',
          'the browser resource UUID from action=list',
        );
        if (args?.confirm !== true) {
          fail('delete removes a cloud browser resource permanently; pass confirm=true to proceed');
        }
        await manager.withClient(key, (client) => client.deleteBrowser(browserId));
        return { text: `Deleted browser resource ${browserId}.` };
      }
      case 'profiles': {
        const name = optionalString(args, 'name');
        const result = await manager.withClient(key, (client) =>
          client.listBrowserProfiles(name ?? null, offset, limit, 'created_at', 'desc'),
        );
        return { text: formatResourceList(result, maxBytes, { kind: 'browser profiles' }) };
      }
      case 'get_profile': {
        const profileId = requireString(args, 'profileId', 'the profile UUID from action=profiles');
        const result = await manager.withClient(key, (client) =>
          client.getBrowserProfile(profileId),
        );
        return { text: summarize(result, maxBytes) };
      }
      case 'create_profile': {
        const name = requireString(args, 'name', 'a 2-40 character lowercase name such as work-profile');
        const description = optionalString(args, 'description');
        const result = await manager.withClient(key, (client) =>
          client.createBrowserProfile(name, description ?? null),
        );
        return { text: `Browser profile requested.\n${summarize(result, maxBytes)}` };
      }
      case 'delete_profile': {
        const profileId = requireString(args, 'profileId', 'the profile UUID from action=profiles');
        if (args?.confirm !== true) {
          fail(
            'delete_profile removes saved cookies and storage permanently; pass confirm=true to proceed',
          );
        }
        await manager.withClient(key, (client) => client.deleteBrowserProfile(profileId));
        return { text: `Deleted browser profile ${profileId}.` };
      }
      default:
        fail(
          `unknown action "${action}". Supported actions: list, get, create, delete, profiles, `
            + 'get_profile, create_profile, delete_profile.',
        );
    }
  }

  return {
    name: 'agentarts_browser_admin',
    description:
      'Manage Huawei Cloud AgentArts browser resources and saved browser profiles: list, inspect, '
      + 'create and delete them. Use it to find the browser resource name that agentarts_browser '
      + 'starts sessions on, or to keep a login state in a profile. It never drives a page. '
      + 'Deleting needs confirm=true.',
    parameters: {
      type: 'object',
      additionalProperties: false,
      properties: {
        action: {
          type: 'string',
          enum: [
            'list',
            'get',
            'create',
            'delete',
            'profiles',
            'get_profile',
            'create_profile',
            'delete_profile',
          ],
          description:
            'list/get/create/delete act on browser resources; profiles/get_profile/'
            + 'create_profile/delete_profile act on saved profiles.',
        },
        browserId: { type: 'string', description: 'get/delete: browser resource UUID.' },
        profileId: { type: 'string', description: 'get_profile/delete_profile: profile UUID.' },
        name: {
          type: 'string',
          description: 'list/profiles filter, or the new name for create/create_profile.',
        },
        description: {
          type: 'string',
          description: 'create/create_profile: optional description up to 4096 characters.',
        },
        apiKeyName: {
          type: 'string',
          description: 'create: API key credential name, required when authType is api_key.',
        },
        authType: {
          type: 'string',
          enum: ['api_key', 'iam'],
          description: 'create: how the sandbox authenticates to the data plane. Defaults to api_key.',
        },
        limit: {
          type: 'integer',
          description: 'list/profiles: page size 1 to 100. Defaults to 20.',
        },
        offset: {
          type: 'integer',
          description: 'list/profiles: pagination offset. Defaults to 0.',
        },
        confirm: {
          type: 'boolean',
          description: 'delete/delete_profile: must be true; deletion is permanent.',
        },
      },
      required: ['action'],
    },
    output: { schema: OUTPUT_SCHEMA, render: renderResult },
    execute,
  };
}
