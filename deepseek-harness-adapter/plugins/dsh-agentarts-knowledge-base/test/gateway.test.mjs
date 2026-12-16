/**
 * Gateway tests for the knowledge base control-plane client.
 *
 * Uses a local HTTP stub server to verify request construction, response
 * parsing, error mapping, timeout handling, and URL normalization. Request
 * signing is a test double.
 */

import test from 'node:test'
import assert from 'node:assert/strict'
import { setImmediate } from 'node:timers/promises'
import { KnowledgeBaseGateway, GatewayError } from '../src/gateway.js'
import { IamAuthError } from '../src/iam-auth.js'
import { startStub, createFakeAuth } from './helpers.mjs'

const BASE_CONFIG = {
  timeoutMs: 5000,
}

const KNOWLEDGE_BASE = {
  id: 'kb-123',
  name: '旅游指导手册',
  authType: 'IAM',
  endpoint: 'https://agentarts.example',
  defaults: { topK: 5, minScore: 0.5, rerank: false },
}

function makeGateway(baseUrl, overrides = {}, knowledgeBaseOverrides = {}, auth = createFakeAuth()) {
  const config = { ...BASE_CONFIG, ...overrides }
  const knowledgeBase = { ...KNOWLEDGE_BASE, endpoint: baseUrl, ...knowledgeBaseOverrides }
  return new KnowledgeBaseGateway(config, knowledgeBase, auth)
}

// ── GatewayError ──

test('GatewayError carries code and message', () => {
  const err = new GatewayError('timeout', 'took too long')
  assert.equal(err.name, 'GatewayError')
  assert.equal(err.code, 'timeout')
  assert.equal(err.message, 'took too long')
  assert.ok(err instanceof Error)
})

// ── baseUrl normalization ──

test('baseUrl strips trailing slashes', () => {
  const gw = makeGateway('http://example.com///')
  assert.equal(gw.baseUrl, 'http://example.com')
})

test('baseUrl adds https scheme when missing', () => {
  const gw = makeGateway('api.example.com')
  assert.equal(gw.baseUrl, 'https://api.example.com')
})

test('baseUrl preserves http scheme', () => {
  const gw = makeGateway('http://localhost:3000')
  assert.equal(gw.baseUrl, 'http://localhost:3000')
})

// ── search: request construction ──

test('search sends POST with correct URL, headers, and body', async () => {
  const stub = await startStub({
    body: { total: 1, search_result_list: [{ doc_id: 'd1', chunk_id: 'c1', title: 'T', chunk_text: 'C', score: 0.9 }] },
  })
  try {
    const gw = makeGateway(stub.url, {}, { id: 'kb-456' })
    await gw.search('test query', { topK: 10, minScore: 0.7, rerank: true })

    const [req] = stub.requests
    assert.equal(req.method, 'POST')
    assert.equal(req.url, '/v1/core/knowledge-bases/kb-456/search')
    assert.equal(req.authorization, 'Bearer fake-token')
    assert.equal(req.contentType, 'application/json')
    assert.deepEqual(req.body, { query: 'test query', top_k: 10, min_score: 0.7, rerank: true })
  } finally {
    await stub.close()
  }
})

test('the signer receives the region of the knowledge base', async () => {
  const stub = await startStub()
  const seen = []
  const auth = {
    async authorize(request) {
      seen.push(request)
      return { ...(request.headers ?? {}), authorization: 'Bearer fake-token' }
    },
  }
  try {
    const gw = makeGateway(stub.url, {}, { region: 'cn-north-4' }, auth)
    await gw.search('test query')

    assert.equal(seen.length, 1)
    assert.equal(seen[0].region, 'cn-north-4')
    assert.equal(seen[0].url, `${stub.url}/v1/core/knowledge-bases/kb-123/search`)
  } finally {
    await stub.close()
  }
})

test('search uses the knowledge base search defaults', async () => {
  const stub = await startStub({ body: { total: 0, search_result_list: [] } })
  try {
    const gw = makeGateway(stub.url, {}, { defaults: { topK: 7, minScore: 0.2, rerank: true } })
    await gw.search('q')

    assert.equal(stub.requests[0].body.rerank, true)
    // top_k and min_score are not sent unless the caller asks for them
    assert.equal(stub.requests[0].body.top_k, undefined)
    assert.equal(stub.requests[0].body.min_score, undefined)
  } finally {
    await stub.close()
  }
})

test('search encodes knowledgeBaseId in URL path', async () => {
  const stub = await startStub({ body: { total: 0, search_result_list: [] } })
  try {
    const gw = makeGateway(stub.url, {}, { id: 'kb/special id' })
    await gw.search('q')

    assert.equal(stub.requests[0].url, '/v1/core/knowledge-bases/kb%2Fspecial%20id/search')
  } finally {
    await stub.close()
  }
})

// ── search: response normalization ──

test('search returns normalized response with total and list', async () => {
  const stub = await startStub({
    body: {
      total: 2,
      search_result_list: [
        { doc_id: 'd1', chunk_id: 'c1', title: 'Doc1', chunk_text: 'Content1', score: 0.95 },
        { doc_id: 'd2', chunk_id: 'c2', title: 'Doc2', chunk_text: 'Content2', score: 0.85 },
      ],
    },
  })
  try {
    const result = await makeGateway(stub.url).search('q')

    assert.equal(result.total, 2)
    assert.equal(result.search_result_list.length, 2)
    assert.equal(result.search_result_list[0].doc_id, 'd1')
    assert.equal(result.search_result_list[0].score, 0.95)
    assert.equal(result.search_result_list[1].doc_id, 'd2')
  } finally {
    await stub.close()
  }
})

test('search handles empty result list', async () => {
  const stub = await startStub({ body: { total: 0, search_result_list: [] } })
  try {
    const result = await makeGateway(stub.url).search('q')
    assert.equal(result.total, 0)
    assert.equal(result.search_result_list.length, 0)
  } finally {
    await stub.close()
  }
})

test('search defaults total to list length when total is missing', async () => {
  const stub = await startStub({
    body: { search_result_list: [{ doc_id: 'd1' }] },
  })
  try {
    const result = await makeGateway(stub.url).search('q')
    assert.equal(result.total, 1)
    assert.equal(result.search_result_list.length, 1)
  } finally {
    await stub.close()
  }
})

test('search normalizes non-object response to empty result', async () => {
  const stub = await startStub({ body: null })
  try {
    const result = await makeGateway(stub.url).search('q')
    assert.equal(result.total, 0)
    assert.equal(result.search_result_list.length, 0)
  } finally {
    await stub.close()
  }
})

test('search fills the fields a hit omits so the output contract holds', async () => {
  const stub = await startStub({
    body: { search_result_list: [{ doc_id: 'd1' }] },
  })
  try {
    const result = await makeGateway(stub.url).search('q')

    assert.equal(result.search_result_list.length, 1)
    assert.equal(result.search_result_list[0].doc_id, 'd1')
    assert.equal(result.search_result_list[0].chunk_id, '')
    assert.equal(result.search_result_list[0].title, '')
    assert.equal(result.search_result_list[0].chunk_text, '')
    assert.equal(result.search_result_list[0].score, 0)
  } finally {
    await stub.close()
  }
})

test('search coerces a numeric string score and drops entries that are not objects', async () => {
  const stub = await startStub({
    body: { search_result_list: [{ doc_id: 'd1', chunk_text: 'c', score: '0.75' }, 'not-an-object', null] },
  })
  try {
    const result = await makeGateway(stub.url).search('q')

    assert.equal(result.search_result_list.length, 1)
    assert.equal(result.search_result_list[0].score, 0.75)
  } finally {
    await stub.close()
  }
})

test('search truncates a fractional total', async () => {
  const stub = await startStub({ body: { total: 3.7, search_result_list: [] } })
  try {
    const result = await makeGateway(stub.url).search('q')
    assert.equal(result.total, 3)
  } finally {
    await stub.close()
  }
})

// ── error handling ──

test('HTTP error with error_code and error_msg maps to GatewayError(http)', async () => {
  const stub = await startStub({
    status: 400,
    body: { error_code: 'AgentArts.05010001', error_msg: '请求参数错误' },
  })
  try {
    await assert.rejects(
      () => makeGateway(stub.url).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'http')
        assert.match(err.message, /AgentArts\.05010001/)
        assert.match(err.message, /请求参数错误/)
        return true
      },
    )
  } finally {
    await stub.close()
  }
})

test('HTTP 403 carries the IAM authorization message', async () => {
  const stub = await startStub({
    status: 403,
    body: {
      error_code: 'AgentArts.05010002',
      error_msg: '禁止访问',
      coded_authorization_message: 'iam5: the credential lacks the knowledge base read role',
    },
  })
  try {
    await assert.rejects(
      () => makeGateway(stub.url).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'http')
        assert.match(err.message, /AgentArts\.05010002/)
        assert.match(err.message, /禁止访问/)
        assert.match(err.message, /iam5: the credential lacks/)
        return true
      },
    )
  } finally {
    await stub.close()
  }
})

test('HTTP error without JSON body uses status code', async () => {
  const stub = await startStub({
    status: 500,
    rawBody: 'Internal Server Error',
    contentType: 'text/plain',
  })
  try {
    await assert.rejects(
      () => makeGateway(stub.url).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'http')
        assert.match(err.message, /HTTP 500/)
        return true
      },
    )
  } finally {
    await stub.close()
  }
})

test('a redirect answer is refused and reported as an HTTP failure', async () => {
  // A redirect would forward the signed request to another host.
  const stub = await startStub({
    status: 302,
    headers: { location: 'http://127.0.0.1:1/elsewhere' },
  })
  try {
    await assert.rejects(
      () => makeGateway(stub.url).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'http')
        assert.match(err.message, /unexpected redirect/)
        return true
      },
    )
    assert.equal(stub.requests.length, 1)
  } finally {
    await stub.close()
  }
})

test('an authentication failure is reported without sending the request', async () => {
  const stub = await startStub({ body: { total: 0, search_result_list: [] } })
  try {
    const auth = {
      authorize() {
        throw new IamAuthError('knowledge base search requires credentials via agentarts-sdk createCredential()')
      },
    }
    await assert.rejects(
      () => makeGateway(stub.url, {}, {}, auth).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'auth')
        assert.match(err.message, /requires credentials/)
        return true
      },
    )
    assert.equal(stub.requests.length, 0)
  } finally {
    await stub.close()
  }
})

test('network error on unreachable host', async () => {
  const gw = makeGateway('http://127.0.0.1:1')
  await assert.rejects(
    () => gw.search('q'),
    (err) => {
      assert.ok(err instanceof GatewayError)
      assert.equal(err.code, 'network')
      return true
    },
  )
})

test('network error reports the fetch cause chain', async () => {
  const cause = Object.assign(new Error('getaddrinfo EAI_AGAIN agentarts.example'), { code: 'EAI_AGAIN' })
  const failure = new TypeError('fetch failed')
  failure.cause = cause
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => {
    throw failure
  }
  try {
    await assert.rejects(
      () => makeGateway('https://agentarts.example').search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'network')
        assert.equal(err.message, 'knowledge base search failed: fetch failed — getaddrinfo EAI_AGAIN agentarts.example')
        return true
      },
    )
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('network error appends a cause code its message omits', async () => {
  const cause = Object.assign(new Error('unable to verify the first certificate'), { code: 'UNABLE_TO_VERIFY_LEAF_SIGNATURE' })
  const failure = new TypeError('fetch failed')
  failure.cause = cause
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => {
    throw failure
  }
  try {
    await assert.rejects(
      () => makeGateway('https://agentarts.example').search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'network')
        assert.equal(
          err.message,
          'knowledge base search failed: fetch failed — unable to verify the first certificate [UNABLE_TO_VERIFY_LEAF_SIGNATURE]',
        )
        return true
      },
    )
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('network error without a cause keeps the fetch message', async () => {
  const failure = new TypeError('fetch failed')
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => {
    throw failure
  }
  try {
    await assert.rejects(
      () => makeGateway('https://agentarts.example').search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'network')
        assert.equal(err.message, 'knowledge base search failed: fetch failed')
        return true
      },
    )
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('network error stops at a self-referencing cause', async () => {
  const failure = new TypeError('fetch failed')
  failure.cause = failure
  const originalFetch = globalThis.fetch
  globalThis.fetch = async () => {
    throw failure
  }
  try {
    await assert.rejects(
      () => makeGateway('https://agentarts.example').search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'network')
        assert.equal(err.message, 'knowledge base search failed: fetch failed')
        return true
      },
    )
  } finally {
    globalThis.fetch = originalFetch
  }
})

test('timeout: short deadline triggers GatewayError(timeout)', async () => {
  const stub = await startStub({
    body: { total: 0, search_result_list: [] },
    delayMs: 500,
  })
  try {
    const gw = makeGateway(stub.url, { timeoutMs: 50 })
    await assert.rejects(
      () => gw.search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'timeout')
        return true
      },
    )
  } finally {
    await stub.close()
  }
})

test('a caller cancellation is rethrown as the caller\'s own reason', async () => {
  const stub = await startStub({
    body: { total: 0, search_result_list: [] },
    delayMs: 500,
  })
  try {
    const gw = makeGateway(stub.url)
    const controller = new AbortController()
    const pending = gw.search('q', { signal: controller.signal })
    setTimeout(() => controller.abort(), 10)
    // The caller recognizes its cancellation by identity, so the gateway
    // must not wrap it.
    await assert.rejects(() => pending, (err) => err === controller.signal.reason)
  } finally {
    await stub.close()
  }
})

test('a caller may cancel with a reason that is not an AbortError', async () => {
  const stub = await startStub({
    body: { total: 0, search_result_list: [] },
    delayMs: 500,
  })
  try {
    const gw = makeGateway(stub.url)
    const controller = new AbortController()
    const pending = gw.search('q', { signal: controller.signal })
    setTimeout(() => controller.abort(new Error('stopped by the user')), 10)
    await assert.rejects(
      () => pending,
      (err) => err === controller.signal.reason && !(err instanceof GatewayError),
    )
  } finally {
    await stub.close()
  }
})

for (const status of [200, 503]) {
  test(`cancellation while reading an HTTP ${status} response keeps the caller's reason`, async (t) => {
    const stub = await startStub({ status, bodyDelayMs: 2000 })
    const controller = new AbortController()
    const reason = new Error('stopped while reading the response')
    const readJson = Response.prototype.json
    t.mock.method(Response.prototype, 'json', function () {
      const pending = readJson.call(this)
      controller.abort(reason)
      return pending
    })
    try {
      const gateway = makeGateway(stub.url)
      await assert.rejects(
        () => gateway.search('q', { signal: controller.signal }),
        (error) => error === reason,
      )
    } finally {
      await stub.close()
    }
  })

  test(`a deadline while reading an HTTP ${status} response is reported as a timeout`, async (t) => {
    const stub = await startStub({ status, bodyDelayMs: 2000 })
    const readJson = t.mock.method(Response.prototype, 'json')
    try {
      const gateway = makeGateway(stub.url, { timeoutMs: 500 })
      await assert.rejects(
        () => gateway.search('q'),
        (error) => error instanceof GatewayError && error.code === 'timeout',
      )
      assert.equal(readJson.mock.callCount(), 1)
    } finally {
      await stub.close()
    }
  })
}

test('a successful response that is not JSON fails', async () => {
  const stub = await startStub({
    status: 200,
    contentType: 'text/html',
    rawBody: '<html>sign in</html>',
  })
  try {
    await assert.rejects(
      () => makeGateway(stub.url).search('q'),
      (err) => {
        assert.ok(err instanceof GatewayError)
        assert.equal(err.code, 'protocol')
        assert.match(err.message, /non-JSON/)
        return true
      },
    )
  } finally {
    await stub.close()
  }
})

/** A signer whose work never finishes, like a credential chain that hangs. */
function hangingSigner() {
  return { authorize: () => new Promise(() => {}) }
}

test('a pre-cancelled search does not start signing', async (t) => {
  const auth = { authorize: t.mock.fn(async () => ({})) }
  const gw = makeGateway('http://127.0.0.1:1', {}, {}, auth)
  const reason = new Error('stopped by the user')

  await assert.rejects(
    () => gw.search('q', { signal: AbortSignal.abort(reason) }),
    (error) => error === reason,
  )
  assert.equal(auth.authorize.mock.callCount(), 0)
})

test('a caller cancellation while signing ends the call with the caller\'s reason', async () => {
  const gw = makeGateway('http://127.0.0.1:1', {}, {}, hangingSigner())
  const controller = new AbortController()
  const pending = gw.search('q', { signal: controller.signal })
  controller.abort(new Error('stopped by the user'))
  await assert.rejects(() => pending, (err) => err === controller.signal.reason)
})

test('a late signing rejection is handled when cancellation occurs as signing starts', async () => {
  const controller = new AbortController()
  const reason = new Error('stopped by the user')
  let rejectSigning
  const auth = {
    authorize: () => new Promise((_resolve, reject) => {
      rejectSigning = reject
      controller.abort(reason)
    }),
  }
  const gw = makeGateway('http://127.0.0.1:1', {}, {}, auth)
  await assert.rejects(
    () => gw.search('q', { signal: controller.signal }),
    (error) => error === reason,
  )
  rejectSigning(new IamAuthError('no credentials'))
  // Let Node report any unhandled rejection before the test exits.
  await setImmediate()
})

test('the deadline while signing is reported as a timeout', async () => {
  const gw = makeGateway('http://127.0.0.1:1', { timeoutMs: 50 }, {}, hangingSigner())
  await assert.rejects(
    () => gw.search('q'),
    (err) => {
      assert.ok(err instanceof GatewayError)
      assert.equal(err.code, 'timeout')
      return true
    },
  )
})
