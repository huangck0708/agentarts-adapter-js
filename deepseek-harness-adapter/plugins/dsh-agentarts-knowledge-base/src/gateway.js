/**
 * The AgentArts knowledge base control-plane client.
 *
 * Wire format:
 *
 * | call | request |
 * | --- | --- |
 * | search | `POST /v1/core/knowledge-bases/{knowledge_base_id}/search` |
 *
 * Request signing is delegated to {@link import('./iam-auth.js').IamAuth}.
 * Failures are reported as {@link GatewayError}; the caller's own cancellation
 * is rethrown unchanged.
 *
 * @module dsh-agentarts-knowledge-base/gateway
 */

import { IamAuthError } from './iam-auth.js'

/**
 * Failure of one gateway call. `code` names the failure:
 *
 * | code | failure |
 * | --- | --- |
 * | `auth` | no signing credentials are available, or the SDK cannot be loaded |
 * | `timeout` | the call exceeded its deadline |
 * | `http` | the control plane answered with a status other than 2xx |
 * | `network` | the request could not be completed |
 * | `protocol` | a 2xx answer that is not a search response |
 *
 * The caller's own cancellation is not a `GatewayError`: it is rethrown as
 * is, so the caller recognizes it by identity.
 */
export class GatewayError extends Error {
  /**
   * @param {string} code - `auth` | `timeout` | `http` | `network` | `protocol`
   * @param {string} message - human readable detail
   */
  constructor(code, message) {
    super(message)
    this.name = 'GatewayError'
    this.code = code
  }
}

/**
 * @typedef {object} KnowledgeSearchResult
 * @property {string} doc_id - document id
 * @property {string} chunk_id - chunk id
 * @property {string} title - document title
 * @property {string} chunk_text - text content
 * @property {number} score - similarity score
 * @property {string} [update_date_time] - update timestamp
 * @property {string} [doc_type] - document type (doc / faq)
 * @property {string} [file_path] - document archive path
 * @property {string} [category] - document category
 * @property {string[]} [tags] - document tags
 * @property {string} [subtitle] - document subtitle
 * @property {string} [repo_id] - knowledge base id
 * @property {string[]} [image_ids] - image ids in the chunk
 * @property {string[]} [image_paths] - image access paths in the chunk
 */

/**
 * @typedef {object} KnowledgeSearchResponse
 * @property {number} total - total hit count
 * @property {KnowledgeSearchResult[]} search_result_list - matched documents
 */

/**
 * @param {unknown} value - candidate value
 * @returns {string} the string, or `''` when the value is not a string
 */
function text(value) {
  return typeof value === 'string' ? value : ''
}

/**
 * @param {unknown} value - candidate value
 * @returns {string|undefined} the string when present
 */
function optionalText(value) {
  return typeof value === 'string' ? value : undefined
}

/**
 * @param {unknown} value - candidate value
 * @returns {string[]} the string entries, or an empty list
 */
function stringList(value) {
  if (!Array.isArray(value)) return []
  return value.filter(entry => typeof entry === 'string')
}

/**
 * The error to throw when a failed call was aborted.
 *
 * The combined signal preserves the first abort reason even if a fetch or
 * body reader rejects with a different error.
 *
 * @param {AbortSignal} signal - the combined cancellation signal
 * @param {AbortSignal} deadline - the plugin's own deadline
 * @param {string} label - the call's label, for the timeout message
 * @param {number} timeoutMs - the deadline in milliseconds
 * @returns {unknown} the reason to throw, or `undefined` if the call was not aborted
 */
function abortFailure(signal, deadline, label, timeoutMs) {
  if (!signal.aborted) return undefined
  if (deadline.aborted && signal.reason === deadline.reason) {
    return new GatewayError('timeout', `${label} exceeded ${timeoutMs}ms`)
  }
  return signal.reason
}

/**
 * Stop waiting for work that cannot be cancelled once the signal fires. The
 * work keeps running in the background and its result is dropped.
 *
 * @param {Promise<any>} work - the work to wait for
 * @param {AbortSignal} signal - the cancellation signal
 * @returns {Promise<any>} the work's result
 */
function untilAborted(work, signal) {
  return new Promise((resolve, reject) => {
    const onAbort = () => reject(signal.reason)
    if (signal.aborted) onAbort()
    else signal.addEventListener('abort', onAbort, { once: true })
    // Signing can trigger cancellation before this wait is installed. Observe
    // the promise in that case too, since the SDK may reject later.
    work.then(resolve, reject).finally(() => signal.removeEventListener('abort', onAbort))
  })
}

/** Whether a failed `fetch` was refused because the endpoint answered with a redirect. */
function refusedRedirect(error) {
  return error?.cause?.code === 'unexpected redirect' || error?.cause?.message === 'unexpected redirect'
}

/**
 * Describe a failed `fetch` together with the causes it carries.
 *
 * `fetch` rejects with `TypeError: fetch failed` and puts the OS-level failure
 * in `error.cause` (`ENOTFOUND`, `ECONNREFUSED`, certificate errors), so the
 * cause chain is the only part that names why the request could not complete.
 * A cause's code is appended only when its own message omits it.
 *
 * @param {unknown} error - the rejection from `fetch`
 * @returns {string} the outermost message followed by each cause, oldest cause last
 */
function networkDetail(error) {
  /** @type {string[]} */
  const parts = []
  let current = error
  // The chain is short in practice; the cap and the identity check bound a
  // malformed or self-referencing chain.
  for (let depth = 0; depth < 5; depth += 1) {
    if (current === undefined) break
    if (!(current instanceof Error)) {
      parts.push(String(current))
      break
    }
    const { code, cause } = /** @type {{code?: unknown, cause?: unknown}} */ (current)
    const codeText = typeof code === 'string' && code !== '' && !current.message.includes(code)
      ? ` [${code}]`
      : ''
    parts.push(`${current.message}${codeText}`)
    if (cause === current) break
    current = cause
  }
  return parts.join(' — ')
}

/**
 * Normalize one search hit into the tool's canonical output shape.
 *
 * `doc_id`, `chunk_id`, `title`, `chunk_text` and `score` are present on every
 * hit; the other fields appear only when the document carries them. Filling
 * them in keeps the output contract satisfied for every hit, so one partially
 * populated row cannot invalidate the whole result.
 *
 * @param {unknown} entry - one entry of `search_result_list`
 * @returns {KnowledgeSearchResult|undefined} the normalized hit, absent when the entry is not an object
 */
function normalizeHit(entry) {
  if (entry === null || typeof entry !== 'object' || Array.isArray(entry)) return undefined
  const hit = /** @type {Record<string, unknown>} */ (entry)

  const score = typeof hit.score === 'number' && Number.isFinite(hit.score)
    ? hit.score
    : typeof hit.score === 'string' && hit.score.trim() !== '' && Number.isFinite(Number(hit.score))
      ? Number(hit.score)
      : 0

  /** @type {KnowledgeSearchResult} */
  const normalized = {
    doc_id: text(hit.doc_id),
    chunk_id: text(hit.chunk_id),
    title: text(hit.title),
    chunk_text: text(hit.chunk_text),
    score,
  }
  const updateDateTime = optionalText(hit.update_date_time)
  if (updateDateTime !== undefined) normalized.update_date_time = updateDateTime
  const docType = optionalText(hit.doc_type)
  if (docType !== undefined) normalized.doc_type = docType
  const filePath = optionalText(hit.file_path)
  if (filePath !== undefined) normalized.file_path = filePath
  const category = optionalText(hit.category)
  if (category !== undefined) normalized.category = category
  const subtitle = optionalText(hit.subtitle)
  if (subtitle !== undefined) normalized.subtitle = subtitle
  const repoId = optionalText(hit.repo_id)
  if (repoId !== undefined) normalized.repo_id = repoId
  const tags = stringList(hit.tags)
  if (tags.length > 0) normalized.tags = tags
  const imageIds = stringList(hit.image_ids)
  if (imageIds.length > 0) normalized.image_ids = imageIds
  const imagePaths = stringList(hit.image_paths)
  if (imagePaths.length > 0) normalized.image_paths = imagePaths
  return normalized
}

/** The knowledge base gateway. One instance per knowledge base. */
export class KnowledgeBaseGateway {
  #config
  #knowledgeBase
  #auth

  /**
   * @param {object} config - resolved configuration (see `resolveConfig`)
   * @param {object} knowledgeBase - the knowledge base this gateway serves
   * @param {import('./iam-auth.js').IamAuth} auth - the request signer
   */
  constructor(config, knowledgeBase, auth) {
    this.#config = config
    this.#knowledgeBase = knowledgeBase
    this.#auth = auth
  }

  /** The knowledge base this gateway serves. */
  get knowledgeBase() {
    return this.#knowledgeBase
  }

  /** Control-plane base URL for this gateway (no trailing slash). */
  get baseUrl() {
    const raw = typeof this.#knowledgeBase.endpoint === 'string'
      ? this.#knowledgeBase.endpoint.trim()
      : ''
    const withScheme = /^https?:\/\//i.test(raw) ? raw : `https://${raw}`
    return withScheme.replace(/\/+$/, '')
  }

  /**
   * One HTTP call, with the deadline and the caller's cancellation wired into
   * `fetch`, so an abandoned request is really aborted.
   *
   * @param {string} method - HTTP method
   * @param {string} path - path beginning with `/`
   * @param {{body?: unknown, signal?: AbortSignal, label: string}} options
   * @returns {Promise<any>} parsed JSON body
   */
  async request(method, path, options) {
    const url = `${this.baseUrl}${path}`
    const timeoutMs = this.#config.timeoutMs
    const timeout = AbortSignal.timeout(timeoutMs)
    const signal =
      options.signal === undefined ? timeout : AbortSignal.any([options.signal, timeout])
    const body = options.body === undefined ? undefined : JSON.stringify(options.body)

    let headers
    try {
      signal.throwIfAborted()
      // An SDK lookup already in progress cannot be cancelled, but the wait
      // for it ends with the call.
      headers = await untilAborted(this.#auth.authorize({
        method,
        url,
        region: this.#knowledgeBase.region,
        headers: { 'content-type': 'application/json' },
        body,
      }, signal), signal)
    } catch (error) {
      const aborted = abortFailure(signal, timeout, options.label, timeoutMs)
      if (aborted !== undefined) throw aborted
      if (error instanceof IamAuthError) throw new GatewayError('auth', error.message)
      throw error
    }

    let response
    try {
      // The endpoint addresses the control plane directly; a redirect would
      // forward the signed request to another host.
      response = await fetch(url, { method, headers, body, signal, redirect: 'error' })
    } catch (error) {
      const aborted = abortFailure(signal, timeout, options.label, timeoutMs)
      if (aborted !== undefined) throw aborted
      if (refusedRedirect(error)) {
        throw new GatewayError('http', `${options.label} failed: unexpected redirect`)
      }
      throw new GatewayError('network', `${options.label} failed: ${networkDetail(error)}`)
    }

    if (!response.ok) {
      let code = 'UNKNOWN_ERROR'
      let message = `HTTP ${response.status}`
      let authorization = ''
      try {
        const payload = await response.json()
        if (typeof payload?.error_code === 'string') code = payload.error_code
        if (typeof payload?.error_msg === 'string') message = payload.error_msg
        // IAM reports why an otherwise valid credential was refused.
        if (typeof payload?.coded_authorization_message === 'string') {
          authorization = payload.coded_authorization_message
        }
      } catch {
        const aborted = abortFailure(signal, timeout, options.label, timeoutMs)
        if (aborted !== undefined) throw aborted
        // A non-JSON error body keeps the HTTP status message.
      }
      const detail = authorization === '' ? message : `${message} (${authorization})`
      throw new GatewayError('http', `${options.label} failed: [${code}] ${detail}`)
    }

    const contentType = response.headers.get('content-type') ?? ''
    // A successful status with another content type is not a search response.
    if (!contentType.startsWith('application/json')) {
      throw new GatewayError('protocol', `${options.label} returned a non-JSON response`)
    }
    try {
      return await response.json()
    } catch (error) {
      const aborted = abortFailure(signal, timeout, options.label, timeoutMs)
      if (aborted !== undefined) throw aborted
      throw new GatewayError('protocol', `${options.label} returned unparseable JSON: ${error instanceof Error ? error.message : String(error)}`)
    }
  }

  /** The path of the search call for this knowledge base. */
  #searchPath() {
    return `/v1/core/knowledge-bases/${encodeURIComponent(this.#knowledgeBase.id)}/search`
  }

  /**
   * Semantic search over one knowledge base.
   *
   * @param {string} query - natural language query
   * @param {{topK?: number, minScore?: number, rerank?: boolean, signal?: AbortSignal}} [options]
   * @returns {Promise<KnowledgeSearchResponse>}
   */
  async search(query, options = {}) {
    /** @type {Record<string, unknown>} */
    const body = { query }
    if (options.topK !== undefined) body.top_k = options.topK
    if (options.minScore !== undefined) body.min_score = options.minScore
    body.rerank = options.rerank === undefined ? this.#knowledgeBase.defaults.rerank : options.rerank

    const payload = await this.request('POST', this.#searchPath(), {
      body,
      signal: options.signal,
      label: 'knowledge base search',
    })

    // Normalize the response: every hit satisfies the output contract, and
    // `total` is the server's hit count, or the number of hits when the server
    // sends no finite count.
    const data = payload !== null && typeof payload === 'object' ? payload : {}
    const entries = Array.isArray(data.search_result_list) ? data.search_result_list : []
    const results = entries
      .map(entry => normalizeHit(entry))
      .filter(hit => hit !== undefined)
    const total = typeof data.total === 'number' && Number.isFinite(data.total)
      ? Math.trunc(data.total)
      : results.length

    return { total, search_result_list: results }
  }
}
