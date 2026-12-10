/**
 * Test helpers for the knowledge base plugin test suite.
 *
 * @module dsh-agentarts-knowledge-base/test/helpers
 */

import { createServer } from 'node:http'

/**
 * Start a local HTTP stub server that records requests and responds with a
 * configurable status, headers, body, and optional delay. The server always
 * binds to 127.0.0.1 on a random port so tests can run in parallel.
 *
 * @param {object} [options]
 * @param {number} [options.status=200] - HTTP status code to respond with.
 * @param {Record<string, string>} [options.headers] - Response headers.
 * @param {unknown} [options.body] - JSON-serializable body (will be JSON.stringify'd).
 * @param {string} [options.rawBody] - Raw response body string; when set, `body` is ignored.
 * @param {string} [options.contentType='application/json'] - Response content-type header.
 * @param {number} [options.delayMs] - Response delay in milliseconds.
 * @param {number} [options.bodyDelayMs] - Delay after flushing headers before sending the response body.
 * @returns {Promise<{url: string, requests: Array<{method: string, url: string, authorization: string, contentType: string, body: unknown}>, close: () => Promise<void>}>}
 */
export async function startStub(options = {}) {
  const requests = []
  const status = options.status ?? 200
  const delayMs = options.delayMs
  const contentType = options.contentType ?? 'application/json'

  const server = createServer((req, res) => {
    let chunks = []
    req.on('data', (chunk) => chunks.push(chunk))
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8')
      let parsed = undefined
      if (raw) {
        try {
          parsed = JSON.parse(raw)
        } catch {
          parsed = raw
        }
      }
      requests.push({
        method: req.method,
        url: req.url,
        authorization: req.headers.authorization ?? '',
        contentType: req.headers['content-type'] ?? '',
        body: parsed,
      })

      const respond = () => {
        let responseBody
        if (options.rawBody !== undefined) {
          responseBody = options.rawBody
        } else if (options.body !== undefined) {
          responseBody = JSON.stringify(options.body)
        } else {
          responseBody = '{}'
        }
        res.writeHead(status, { 'content-type': contentType, ...options.headers })
        if (options.bodyDelayMs === undefined) {
          res.end(responseBody)
        } else {
          res.flushHeaders()
          const timer = setTimeout(() => res.end(responseBody), options.bodyDelayMs)
          res.once('close', () => clearTimeout(timer))
        }
      }

      if (delayMs) {
        setTimeout(respond, delayMs)
      } else {
        respond()
      }
    })
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  const { port } = server.address()
  const url = `http://127.0.0.1:${port}`

  return {
    url,
    requests,
    close: () => new Promise((resolve) => server.close(() => resolve())),
  }
}

/**
 * A stand-in for the request signer.
 *
 * The gateway tests inject this double so the request pipeline stays testable
 * without real credentials.
 *
 * @returns {{authorize: Function}}
 */
export function createFakeAuth() {
  return {
    async authorize(request) {
      return { ...(request.headers ?? {}), authorization: 'Bearer fake-token' }
    },
  }
}
