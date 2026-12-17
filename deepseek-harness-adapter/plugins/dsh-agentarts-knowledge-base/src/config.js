/**
 * Config resolution for the knowledge base plugin.
 *
 * The knowledge bases come from `agent_metadata.knowledge_config`, which the
 * Adapter forwards as `DSH_KNOWLEDGE_BASE_CONFIG`:
 *
 * ```json
 * [{ "id": "123", "name": "旅游指导手册", "auth_type": "IAM",
 *    "endpoint": "https://agentarts.cn-north-4.myhuaweicloud.com",
 *    "search_config": { "top_k": 5, "min_score": 0.5, "rerank": false } }]
 * ```
 *
 * The bundle patch row carries the same shape, so a local run needs no
 * platform metadata.
 *
 * `auth_type` is matched case-insensitively: the platform may send `IAM`, `iam`
 * or `Iam`.
 *
 * The region is needed for the V11-HMAC-SHA256 request signature. It comes from
 * the endpoint host (`agentarts.cn-north-4` carries `cn-north-4`) and falls back
 * to `HUAWEICLOUD_SDK_REGION` when the host names no region.
 *
 * Precedence: environment > bundle patch row > built-in defaults.
 *
 * | variable | required | meaning |
 * | --- | --- | --- |
 * | `DSH_KNOWLEDGE_BASE_ENABLED` | no | master switch (`true`/`false`) |
 * | `DSH_KNOWLEDGE_BASE_CONFIG` | to register the tool | the knowledge base list (JSON array) |
 * | `DSH_KNOWLEDGE_BASE_TIMEOUT_MS` | no | request deadline in ms (clamped to 100-120000) |
 * | `HUAWEICLOUD_SDK_REGION` | to sign requests when the endpoint host names no region | the region of the V11-HMAC-SHA256 credential scope |
 *
 * @module dsh-agentarts-knowledge-base/config
 */

// ── Environment variable names ──

const ENV_ENABLED = 'DSH_KNOWLEDGE_BASE_ENABLED'
const ENV_CONFIG = 'DSH_KNOWLEDGE_BASE_CONFIG'
const ENV_TIMEOUT_MS = 'DSH_KNOWLEDGE_BASE_TIMEOUT_MS'

/** Deployment-provided region variable; fallback when the endpoint host names no region. */
export const REGION_ENV = 'HUAWEICLOUD_SDK_REGION'

// ── Defaults ──

export const DEFAULT_TIMEOUT_MS = 15_000
export const DEFAULT_TOP_K = 5
export const DEFAULT_MIN_SCORE = 0.5
export const DEFAULT_RERANK = false

/** The search API accepts `top_k` between 1 and 1000. */
export const TOP_K_RANGE = { min: 1, max: 1000 }

/** The search API accepts `min_score` between 0 and 1. */
export const MIN_SCORE_RANGE = { min: 0, max: 1 }

/** The only authentication type the plugin accepts. */
export const AUTH_TYPE_IAM = 'IAM'

// ── Helpers ──

function asString(value, fallback = '') {
  return typeof value === 'string' && value.trim() !== '' ? value.trim() : fallback
}

function asBool(value, fallback) {
  if (typeof value === 'boolean') return value
  if (typeof value === 'string') {
    const lower = value.trim().toLowerCase()
    if (lower === 'true' || lower === '1') return true
    if (lower === 'false' || lower === '0') return false
  }
  return fallback
}

/**
 * Read a finite number from a number or a numeric string.
 *
 * @param {unknown} value - candidate value
 * @returns {number|undefined} the number, or `undefined` when unusable
 */
function numeric(value) {
  if (typeof value === 'number') return Number.isFinite(value) ? value : undefined
  if (typeof value === 'string' && value.trim() !== '') {
    const parsed = Number(value.trim())
    return Number.isFinite(parsed) ? parsed : undefined
  }
  return undefined
}

function asNumber(value, fallback, { min = Number.NEGATIVE_INFINITY, max = Number.POSITIVE_INFINITY } = {}) {
  const n = numeric(value)
  if (n === undefined) return fallback
  return Math.min(max, Math.max(min, n))
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

/** A Huawei Cloud region label, such as `cn-north-4`. */
const REGION_LABEL = /^[a-z]{2,4}(?:-[a-z0-9]+)+-\d+$/

/**
 * Read the region from an endpoint host.
 *
 * The regional endpoints carry the region as a host label, as in
 * `agentarts.cn-north-4.myhuaweicloud.com`.
 *
 * @param {string} endpoint - endpoint URL or host
 * @returns {string} the region, empty when the host names none
 */
export function regionFromEndpoint(endpoint) {
  const text = asString(endpoint)
  if (text === '') return ''
  let host
  try {
    host = new URL(/^https?:\/\//i.test(text) ? text : `https://${text}`).hostname
  } catch {
    // An endpoint that is not a URL names no region; signing then fails loud.
    return ''
  }
  return host.split('.').find(label => REGION_LABEL.test(label)) ?? ''
}

/**
 * Read the region from the deployment's region variable.
 *
 * @param {Record<string, string|undefined>} env - environment source
 * @returns {string} the region, empty when none is set
 */
function regionFromEnv(env) {
  return asString(env[REGION_ENV])
}

/**
 * Parse one knowledge base entry.
 *
 * `id` identifies the knowledge base in the request path, `name` labels it for
 * the model, `auth_type` must be `IAM` (any case), the only supported
 * authentication type, `endpoint` is the regional data-plane address, and
 * `search_config` carries the search defaults; out-of-range values are clamped.
 *
 * @param {unknown} raw - one entry of the knowledge base list
 * @returns {object|undefined} the parsed entry, absent when the entry is not an object or has no id
 */
export function parseKnowledgeBase(raw) {
  if (!isPlainObject(raw)) return undefined
  const id = asString(raw.id)
  if (id === '') return undefined
  const search = isPlainObject(raw.search_config) ? raw.search_config : {}

  return {
    id,
    name: asString(raw.name) || id,
    authType: asString(raw.auth_type).toUpperCase() || AUTH_TYPE_IAM,
    endpoint: asString(raw.endpoint),
    defaults: {
      topK: Math.round(asNumber(search.top_k, DEFAULT_TOP_K, TOP_K_RANGE)),
      minScore: asNumber(search.min_score, DEFAULT_MIN_SCORE, MIN_SCORE_RANGE),
      rerank: asBool(search.rerank, DEFAULT_RERANK),
    },
  }
}

/**
 * Parse a knowledge base list.
 *
 * Entries are keyed by `id`: the same id is the same knowledge base, so a
 * repeated id keeps the first entry and the rest are dropped.
 *
 * @param {unknown} raw - a list of knowledge base entries
 * @returns {object[]} the parsed entries, skipping unusable and duplicate ones
 */
export function parseKnowledgeBases(raw) {
  if (!Array.isArray(raw)) return []
  const parsed = []
  const seen = new Set()
  for (const entry of raw) {
    const knowledgeBase = parseKnowledgeBase(entry)
    if (knowledgeBase === undefined) continue
    if (seen.has(knowledgeBase.id)) continue
    seen.add(knowledgeBase.id)
    parsed.push(knowledgeBase)
  }
  return parsed
}

/**
 * Parse the platform's `DSH_KNOWLEDGE_BASE_CONFIG` payload.
 *
 * @param {string|undefined} raw - the JSON text
 * @returns {object[]} the parsed knowledge bases, empty when the payload is absent or unusable
 */
export function parseConfigPayload(raw) {
  const text = asString(raw)
  if (text === '') return []
  let parsed
  try {
    parsed = JSON.parse(text)
  } catch {
    return []
  }
  return parseKnowledgeBases(parsed)
}

/**
 * Resolve the configuration from every source into one fully defaulted object.
 *
 * @param {object|undefined} raw - config object from the bundle patch row
 * @param {Record<string, string|undefined>} [env] - environment source
 * @returns {object} resolved configuration
 */
export function resolveConfig(raw, env = process.env) {
  const layer = isPlainObject(raw) ? raw : {}

  const fromEnv = parseConfigPayload(env[ENV_CONFIG])
  const fromRow = parseKnowledgeBases(layer.knowledgeBases)
  // The list comes whole from the first source that carries one; the sources
  // are alternatives, not layers to merge per knowledge base.
  const knowledgeBases = (fromEnv.length > 0 ? fromEnv : fromRow).map((entry) => ({
    ...entry,
    // The endpoint host is the region the request actually reaches and the data
    // plane validates, so it wins. The deployment region variable is only the
    // fallback for endpoints that name no region: enabling the memory base
    // injects a default region that must not mis-sign requests sent elsewhere.
    region: regionFromEndpoint(entry.endpoint) || regionFromEnv(env),
  }))

  return {
    enabled: asBool(env[ENV_ENABLED], asBool(layer.enabled, true)),
    knowledgeBases,
    timeoutMs: asNumber(
      numeric(env[ENV_TIMEOUT_MS]) ?? numeric(layer.timeoutMs),
      DEFAULT_TIMEOUT_MS,
      { min: 100, max: 120_000 },
    ),
  }
}

/**
 * Whether the plugin has everything it needs to register its tool.
 *
 * Signing credentials are not checked here: like `dsh-agentarts-skill`, the plugin
 * takes them from the AgentArts SDK credential chain when a request is made. The
 * region is checked here: the V11-HMAC-SHA256 signature covers it, and a request
 * signed for the wrong region is refused.
 *
 * @param {object} config - resolved configuration
 * @returns {{ok: true} | {ok: false, reason: string}}
 */
export function checkReady(config) {
  if (config.knowledgeBases.length === 0) {
    return { ok: false, reason: `no knowledge base is configured (export ${ENV_CONFIG} or set knowledgeBases in config)` }
  }
  const withoutEndpoint = config.knowledgeBases.find(entry => entry.endpoint === '')
  if (withoutEndpoint !== undefined) {
    return { ok: false, reason: `knowledge base "${withoutEndpoint.id}" has no endpoint` }
  }
  const otherAuth = config.knowledgeBases.find(entry => entry.authType !== AUTH_TYPE_IAM)
  if (otherAuth !== undefined) {
    return { ok: false, reason: `knowledge base "${otherAuth.id}" uses the unsupported auth type "${otherAuth.authType}"` }
  }
  const withoutRegion = config.knowledgeBases.find(entry => entry.region === '')
  if (withoutRegion !== undefined) {
    return {
      ok: false,
      reason: `knowledge base "${withoutRegion.id}" has no region for the V11-HMAC-SHA256 signature `
        + `(use an endpoint like agentarts.<region>.myhuaweicloud.com, or export ${REGION_ENV})`,
    }
  }
  return { ok: true }
}
