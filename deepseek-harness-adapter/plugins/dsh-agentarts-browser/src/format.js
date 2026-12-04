/**
 * Bounded, human-readable projections of AgentArts browser responses.
 *
 * The data plane returns service-shaped JSON whose exact fields are not part of
 * the SDK contract (`Browser.invoke` returns the response body unchanged), so
 * every formatter here is deliberately defensive: it reports what it recognized
 * and falls back to bounded JSON instead of guessing.
 *
 * @module dsh-agentarts-browser/format
 */

/** Keys that carry an encoded screenshot before any other key is considered. */
const IMAGE_KEYS = [
  'data',
  'image',
  'image_base64',
  'screenshot',
  'screenshot_base64',
  'base64',
  'content',
  'body',
  'result',
];

/** Keys that carry a downloadable image URL in a screenshot response. */
const IMAGE_URL_KEYS = ['screenshot_url', 'image_url', 'download_url', 'url'];

/** Keys whose string value is binary rather than readable text. */
const BINARY_KEY_PATTERN = /(base64|image|screenshot|data)/iu;

/**
 * @param {Buffer} data
 * @returns {string | null}
 */
export function sniffMediaType(data) {
  if (
    data.length >= 8 &&
    data[0] === 0x89 &&
    data[1] === 0x50 &&
    data[2] === 0x4e &&
    data[3] === 0x47
  ) {
    return 'image/png';
  }
  if (data.length >= 3 && data[0] === 0xff && data[1] === 0xd8 && data[2] === 0xff) {
    return 'image/jpeg';
  }
  if (data.length >= 6 && data.subarray(0, 6).toString('latin1').startsWith('GIF8')) {
    return 'image/gif';
  }
  if (
    data.length >= 12 &&
    data.subarray(0, 4).toString('latin1') === 'RIFF' &&
    data.subarray(8, 12).toString('latin1') === 'WEBP'
  ) {
    return 'image/webp';
  }
  return null;
}

/**
 * Decode one candidate string into image bytes, accepting a data URI.
 *
 * @param {unknown} value
 * @returns {{ data: Buffer, mediaType: string } | null}
 */
export function decodeImagePayload(value) {
  if (typeof value !== 'string') {
    return null;
  }
  let raw = value.trim();
  if (raw === '') {
    return null;
  }
  const dataUri = /^data:image\/[a-z0-9.+-]+;base64,(.*)$/isu.exec(raw);
  if (dataUri !== null) {
    raw = dataUri[1];
  }
  const normalized = raw.replace(/\s+/gu, '');
  // Too short or not base64 at all; the signature check below is the real gate.
  if (normalized.length < 32 || !/^[A-Za-z0-9+/]+={0,2}$/u.test(normalized)) {
    return null;
  }
  const data = Buffer.from(normalized, 'base64');
  const mediaType = sniffMediaType(data);
  if (mediaType === null) {
    return null;
  }
  return { data, mediaType };
}

/**
 * @param {unknown} value
 * @returns {boolean}
 */
function isRecord(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

/**
 * Content blocks arrive as a map keyed by decimal index (`{"0": {...}}`) or as
 * a plain array.
 *
 * @param {unknown} value
 * @returns {any[]}
 */
export function toBlockArray(value) {
  if (Array.isArray(value)) {
    return value;
  }
  if (!isRecord(value)) {
    return [];
  }
  return Object.keys(/** @type {Record<string, any>} */ (value))
    .sort((a, b) => Number(a) - Number(b))
    .map((key) => /** @type {Record<string, any>} */ (value)[key]);
}

/**
 * Unwrap the data plane's action envelope.
 *
 * A successful `invoke` answers `{ result: { content, is_error,
 * structured_content } }`: `content` carries MCP-style blocks (text, or the
 * screenshot image), `structured_content` the action-specific fields, and
 * `is_error` marks a failed action that still returned HTTP 200.
 *
 * @param {unknown} raw
 * @returns {{
 *   content: any[],
 *   structured: Record<string, any> | null,
 *   isError: boolean,
 *   result: Record<string, any> | null,
 * }}
 */
export function unwrapEnvelope(raw) {
  if (!isRecord(raw)) {
    return { content: [], structured: null, isError: false, result: null };
  }
  const outer = /** @type {Record<string, any>} */ (raw);
  const result = isRecord(outer.result) ? /** @type {Record<string, any>} */ (outer.result) : outer;
  return {
    content: toBlockArray(result.content),
    structured: isRecord(result.structured_content)
      ? /** @type {Record<string, any>} */ (result.structured_content)
      : null,
    isError: result.is_error === true,
    result,
  };
}

/**
 * The service's own message for an action, from its text content blocks.
 *
 * @param {unknown} raw
 * @param {number} [maxChars]
 * @returns {string}
 */
export function serviceMessage(raw, maxChars = 600) {
  const { content } = unwrapEnvelope(raw);
  const text = content
    .map((block) => (typeof block?.text === 'string' ? block.text.trim() : ''))
    .filter((entry) => entry !== '')
    .join('\n');
  return text.length > maxChars ? `${text.slice(0, maxChars)}…` : text;
}

/**
 * The page URL an action landed on, when the service reports one.
 *
 * @param {unknown} raw
 * @returns {string | null}
 */
export function landingUrl(raw) {
  const { content, structured } = unwrapEnvelope(raw);
  const direct = structured?.current_url ?? structured?.url;
  if (typeof direct === 'string' && direct !== '') {
    return direct;
  }
  for (const block of content) {
    if (typeof block?.text !== 'string') {
      continue;
    }
    try {
      const parsed = JSON.parse(block.text);
      if (isRecord(parsed)) {
        const url = /** @type {Record<string, any>} */ (parsed).url;
        if (typeof url === 'string' && url !== '') {
          return url;
        }
      }
    } catch {
      // Not JSON; keep looking.
    }
  }
  return null;
}

/**
 * Find the encoded screenshot in a data-plane response, searching the keys that
 * commonly carry it before walking the rest of the object graph.
 *
 * @param {unknown} value
 * @param {number} [maxDepth]
 * @returns {{ data: Buffer, mediaType: string } | null}
 */
export function extractScreenshotImage(value, maxDepth = 5) {
  const seen = new Set();
  /** @type {Array<{ node: unknown, depth: number }>} */
  const queue = [{ node: value, depth: 0 }];
  while (queue.length > 0) {
    const current = queue.shift();
    if (current === undefined || current.depth > maxDepth) {
      continue;
    }
    const node = current.node;
    if (typeof node === 'string') {
      const image = decodeImagePayload(node);
      if (image !== null) {
        return image;
      }
      continue;
    }
    if (node === null || typeof node !== 'object') {
      continue;
    }
    if (seen.has(node)) {
      continue;
    }
    seen.add(node);

    const record = /** @type {Record<string, any>} */ (node);
    const prioritized = [];
    for (const key of IMAGE_KEYS) {
      if (key in record) {
        prioritized.push({ node: record[key], depth: current.depth + 1 });
      }
    }
    queue.unshift(...prioritized);
    if (!Array.isArray(node)) {
      for (const key of Object.keys(record)) {
        if (!IMAGE_KEYS.includes(key)) {
          queue.push({ node: record[key], depth: current.depth + 1 });
        }
      }
    } else {
      for (const entry of /** @type {any[]} */ (node)) {
        queue.push({ node: entry, depth: current.depth + 1 });
      }
    }
  }
  return null;
}

/**
 * Find a link to the screenshot instead of inline bytes.
 *
 * @param {unknown} value
 * @returns {string | null}
 */
export function extractImageUrl(value) {
  if (value === null || typeof value !== 'object') {
    return null;
  }
  const record = /** @type {Record<string, any>} */ (value);
  for (const key of IMAGE_URL_KEYS) {
    const candidate = record[key];
    if (typeof candidate === 'string' && /^https?:\/\//iu.test(candidate)) {
      return candidate;
    }
  }
  for (const key of ['result', 'data', 'body']) {
    const nested = record[key];
    if (nested !== null && typeof nested === 'object') {
      const url = extractImageUrl(nested);
      if (url !== null) {
        return url;
      }
    }
  }
  return null;
}

/**
 * Replace encoded binary with a size marker so text output stays readable.
 *
 * @param {unknown} value
 * @param {number} [depth]
 * @returns {unknown}
 */
export function redactBinary(value, depth = 0) {
  if (depth > 8) {
    return '…';
  }
  if (typeof value === 'string') {
    return value.length > 512 && /^[A-Za-z0-9+/=\s]+$/u.test(value)
      ? `<${value.length} characters of encoded binary omitted>`
      : value;
  }
  if (value === null || typeof value !== 'object') {
    return value;
  }
  if (Array.isArray(value)) {
    return value.map((entry) => redactBinary(entry, depth + 1));
  }
  /** @type {Record<string, unknown>} */
  const result = {};
  for (const [key, entry] of Object.entries(/** @type {Record<string, unknown>} */ (value))) {
    if (BINARY_KEY_PATTERN.test(key) && typeof entry === 'string' && entry.length > 512) {
      const image = decodeImagePayload(entry);
      result[key] =
        image === null
          ? `<${entry.length} characters of encoded binary omitted>`
          : `<${image.mediaType}, ${image.data.length} bytes of encoded image omitted>`;
    } else {
      result[key] = redactBinary(entry, depth + 1);
    }
  }
  return result;
}

/**
 * Cut text to a byte budget, marking the cut.
 *
 * @param {string} value
 * @param {number} maxBytes
 * @returns {string}
 */
export function truncate(value, maxBytes) {
  if (Buffer.byteLength(value, 'utf8') <= maxBytes) {
    return value;
  }
  const buffer = Buffer.from(value, 'utf8').subarray(0, maxBytes);
  // Do not split a multi-byte sequence.
  let end = buffer.length;
  while (end > 0 && (buffer[end - 1] & 0xc0) === 0x80) {
    end -= 1;
  }
  return `${buffer.subarray(0, end).toString('utf8')}\n… (truncated at ${maxBytes} bytes)`;
}

/**
 * Bounded JSON or text for anything the plugin does not model explicitly.
 *
 * @param {unknown} value
 * @param {number} maxBytes
 * @returns {string}
 */
export function summarize(value, maxBytes) {
  let rendered;
  if (typeof value === 'string') {
    rendered = value;
  } else if (value === undefined) {
    rendered = '(no response body)';
  } else {
    try {
      rendered = JSON.stringify(redactBinary(value), null, 2) ?? String(value);
    } catch {
      rendered = String(value);
    }
  }
  return truncate(rendered, maxBytes);
}

/**
 * @param {unknown} error
 * @returns {string}
 */
export function formatError(error) {
  if (error instanceof Error) {
    return error.message;
  }
  return String(error);
}

/**
 * @param {unknown} value
 * @returns {string | null}
 */
function pageField(value, ...keys) {
  if (value === null || typeof value !== 'object') {
    return null;
  }
  const record = /** @type {Record<string, any>} */ (value);
  for (const key of keys) {
    const field = record[key];
    if (typeof field === 'string' && field.trim() !== '') {
      return field.trim();
    }
    if (typeof field === 'number' && Number.isFinite(field)) {
      return String(field);
    }
  }
  return null;
}

/**
 * Project `get_page_info` into a short description of the current page.
 *
 * @param {unknown} raw
 * @param {number} maxBytes
 * @returns {string}
 */
export function formatPageInfo(raw, maxBytes) {
  const { content, structured } = unwrapEnvelope(raw);
  /** @type {Record<string, any>} */
  let parsedContent = {};
  for (const block of content) {
    if (typeof block?.text === 'string') {
      try {
        const parsed = JSON.parse(block.text);
        if (isRecord(parsed)) {
          parsedContent = { ...parsedContent, .../** @type {Record<string, any>} */ (parsed) };
        }
      } catch {
        // Not JSON.
      }
    }
  }
  const source = { ...parsedContent, ...(structured ?? {}) };
  const url = pageField(source, 'current_url', 'url', 'page_url');
  const title = pageField(source, 'page_title', 'title');
  const tabId = pageField(source, 'tab_id', 'active_tab_id', 'tabId');
  const count = pageField(source, 'tab_count', 'tabCount');
  if (url === null && title === null && tabId === null && count === null) {
    return summarize(raw, maxBytes);
  }
  const lines = [];
  if (title !== null) {
    lines.push(`Title: ${title}`);
  }
  if (url !== null) {
    lines.push(`URL: ${url}`);
  }
  if (tabId !== null) {
    lines.push(`Active tab: ${tabId}`);
  }
  if (count !== null) {
    lines.push(`Open tabs: ${count}`);
  }
  // Keep any extra structured detail the service returned, minus the fields
  // already rendered and the execution bookkeeping the model does not act on.
  const rest = { ...source };
  for (const key of [
    'url',
    'page_url',
    'current_url',
    'title',
    'page_title',
    'tab_id',
    'tabId',
    'tab_count',
    'tabCount',
    'active_tab_id',
    'action_id',
    'execution_time',
    'tabs',
  ]) {
    delete rest[key];
  }
  if (Object.keys(rest).length > 0) {
    const extra = summarize(rest, Math.max(1024, Math.floor(maxBytes / 3)));
    lines.push('', extra);
  }
  return truncate(lines.join('\n'), maxBytes);
}

/**
 * Project `list_tabs` into one line per tab, marking the active one.
 *
 * @param {unknown} raw
 * @param {number} maxBytes
 * @returns {string}
 */
export function formatTabList(raw, maxBytes) {
  const { structured, result } = unwrapEnvelope(raw);
  const tabs = toBlockArray(structured?.tabs ?? result?.tabs ?? null);
  if (tabs.length === 0) {
    if (structured?.tabs !== undefined || result?.tabs !== undefined) {
      return 'No open tabs.';
    }
    return summarize(raw, maxBytes);
  }
  const lines = [`${tabs.length} open tab${tabs.length === 1 ? '' : 's'}:`];
  for (const tab of tabs) {
    const entry = isRecord(tab) ? /** @type {Record<string, any>} */ (tab) : { tab_id: String(tab) };
    const id = pageField(entry, 'tab_id', 'id', 'tabId') ?? '(no id)';
    const title = pageField(entry, 'title') ?? '';
    const url = pageField(entry, 'url') ?? '';
    const marker = entry.active === true ? '* ' : '- ';
    lines.push(`${marker}${id}${title === '' ? '' : ` ${title}`}${url === '' ? '' : ` — ${url}`}`);
  }
  return truncate(lines.join('\n'), maxBytes);
}

/**
 * Summarize a `startSession` response without leaking stream credentials.
 *
 * @param {Record<string, any>} result
 * @returns {string}
 */
export function formatSessionStarted(result) {
  const record = result !== null && typeof result === 'object' ? result : {};
  const browserName = typeof record.browser_name === 'string' ? record.browser_name : '(unknown)';
  const sessionId = typeof record.session_id === 'string' ? record.session_id : '(unknown)';
  const timeout =
    typeof record.session_timeout === 'number'
      ? record.session_timeout
      : typeof record.timeout === 'number'
        ? record.timeout
        : null;
  const streams =
    record.streams !== null && typeof record.streams === 'object'
      ? /** @type {Record<string, any>} */ (record.streams)
      : {};
  const streamNames = Object.keys(streams).filter((key) => {
    const stream = streams[key];
    return stream !== null && typeof stream === 'object';
  });
  const lines = [`Browser session started: browser=${browserName} session=${sessionId}`];
  if (timeout !== null) {
    lines.push(`Timeout: ${timeout}s`);
  }
  if (streamNames.length > 0) {
    lines.push(`Streams: ${streamNames.join(', ')}`);
  }
  lines.push(
    'The session is reused by later actions in this conversation; call action=stop to release it.',
  );
  return lines.join('\n');
}

/**
 * Summarize a `getSession` response.
 *
 * @param {unknown} result
 * @param {number} maxBytes
 * @param {{ browserName?: string | null, sessionId?: string | null, startedAt?: number }} [known]
 * @returns {string}
 */
export function formatSessionStatus(result, maxBytes, known = {}) {
  const lines = [];
  if (known.browserName) {
    lines.push(`Browser: ${known.browserName}`);
  }
  if (known.sessionId) {
    lines.push(`Session: ${known.sessionId}`);
  }
  if (known.startedAt !== undefined) {
    lines.push(`Started: ${new Date(known.startedAt).toISOString()}`);
  }
  // The stream endpoints are internal transport coordinates (and a future
  // credential carrier); the model only needs to know which streams exist.
  const record =
    result !== null && typeof result === 'object'
      ? /** @type {Record<string, any>} */ (result)
      : {};
  const projection = { ...record };
  delete projection.streams;
  const streams =
    record.streams !== null && typeof record.streams === 'object' ? record.streams : null;
  if (streams !== null) {
    const names = Object.keys(streams);
    if (names.length > 0) {
      lines.push(`Streams: ${names.join(', ')}`);
    }
  }
  lines.push('', summarize(projection, Math.max(1024, maxBytes - 512)));
  return truncate(lines.join('\n'), maxBytes);
}

/**
 * Describe the browser resources and profiles a control-plane call returned.
 *
 * @param {unknown} result
 * @param {number} maxBytes
 * @param {{ kind?: string }} [options]
 * @returns {string}
 */
export function formatResourceList(result, maxBytes, options = {}) {
  const record =
    result !== null && typeof result === 'object'
      ? /** @type {Record<string, any>} */ (result)
      : {};
  const items = Array.isArray(record.items)
    ? record.items
    : Array.isArray(record.browsers)
      ? record.browsers
      : Array.isArray(record.profiles)
        ? record.profiles
        : null;
  if (items === null) {
    return summarize(result, maxBytes);
  }
  const total = typeof record.total_count === 'number' ? record.total_count : items.length;
  const kind = options.kind ?? 'resources';
  if (items.length === 0) {
    return `No ${kind} found (total 0).`;
  }
  const lines = [`${items.length} of ${total} ${kind}:`];
  for (const item of items) {
    const entry =
      item !== null && typeof item === 'object'
        ? /** @type {Record<string, any>} */ (item)
        : {};
    const name = typeof entry.name === 'string' ? entry.name : '(unnamed)';
    const id = typeof entry.id === 'string' ? entry.id : '(no id)';
    const status = typeof entry.status === 'string' ? ` status=${entry.status}` : '';
    const authType = typeof entry.auth_type === 'string' ? ` auth=${entry.auth_type}` : '';
    lines.push(`- ${name} (${id})${status}${authType}`);
  }
  if (total > items.length) {
    lines.push(`… ${total - items.length} more not shown; raise limit or use offset.`);
  }
  return truncate(lines.join('\n'), maxBytes);
}
