/**
 * Unit tests for the IAM authentication.
 *
 * Signing credentials come from the AgentArts SDK credential chain, the same
 * resolution `dsh-agentarts-skill` uses for OBS, and are resolved again for every
 * request. Requests carry the SDK's V11-HMAC-SHA256 signature, whose credential
 * scope names the region.
 */

import test from 'node:test'
import assert from 'node:assert/strict'

import { IamAuth, IamAuthError, resolveCredentials, AK_ENV, SK_ENV } from '../src/iam-auth.js'

const REQUEST = {
  method: 'POST',
  url: 'https://agentarts.cn-north-4.myhuaweicloud.com/v1/core/knowledge-bases/123/search',
  region: 'cn-north-4',
  headers: { 'content-type': 'application/json' },
  body: '{"query":"q"}',
}

/** Shaped like the credentials the SDK chain returns. */
const CREDENTIALS = { ak: 'AKIDEXAMPLE', sk: 'SECRETEXAMPLE', securityToken: 'STSTOKEN' }

/**
 * A stand-in for the SDK V11 signer: it records what it was asked to sign and
 * stamps the region into the Authorization header the way the SDK does.
 *
 * @param {object[]} [signed] - receives one record per signature
 * @returns {{createV11Signer: Function}} the signer module
 */
function createSignerDouble(signed = []) {
  return {
    createV11Signer(ak, sk, region) {
      return {
        sign(method, path, queryParams, headers) {
          signed.push({ ak, sk, region, method, path, queryParams, headers })
          return {
            ...headers,
            Authorization: `V11-HMAC-SHA256 Credential=${ak}/${region}/apic, SignedHeaders=host, Signature=fake`,
          }
        },
      }
    },
  }
}

/** A credential factory that counts how often it is asked. */
function createCredentialFactory(credentials = CREDENTIALS) {
  const calls = []
  return {
    calls,
    async factory() {
      calls.push(credentials)
      return credentials
    },
  }
}

/** A log that records what the plugin would report. */
function createLog() {
  const warnings = []
  return { warnings, log: { warn: (message) => warnings.push(message) } }
}

/** A loader whose module cannot be found, as Node reports a missing package. */
function missingModule() {
  return async () => {
    throw Object.assign(
      new Error("Cannot find package '@huaweicloud/agentarts-sdk' imported from C:\\app\\iam-auth.js"),
      { code: 'ERR_MODULE_NOT_FOUND' },
    )
  }
}

// ── Credential resolution ──

test('credentials are resolved through the SDK credential chain', async () => {
  const credentials = await resolveCredentials({
    loadCredentialModule: async () => ({ createCredential: () => CREDENTIALS }),
  })

  assert.equal(credentials, CREDENTIALS)
})

test('cancelling while the SDK loads skips the credential chain', async (t) => {
  const controller = new AbortController()
  const reason = new Error('stopped by the user')
  const createCredential = t.mock.fn(async () => CREDENTIALS)
  let finishLoading
  const auth = new IamAuth({
    loadCredentialModule: () => new Promise((resolve) => { finishLoading = resolve }),
    loadSigner: async () => createSignerDouble(),
  })

  const pending = auth.authorize(REQUEST, controller.signal)
  controller.abort(reason)
  finishLoading({ createCredential })

  await assert.rejects(pending, (error) => error === reason)
  assert.equal(createCredential.mock.callCount(), 0)
})

test('credentials are resolved again for every request', async () => {
  const source = createCredentialFactory()
  const auth = new IamAuth({
    credentialFactory: source.factory,
    loadSigner: async () => createSignerDouble(),
  })

  await auth.authorize(REQUEST)
  await auth.authorize(REQUEST)

  // The temporary credentials the runtime metadata service returns expire,
  // so the plugin does not cache them.
  assert.equal(source.calls.length, 2)
})

test('a credential chain that finds nothing names the SDK chain and the environment variables', async () => {
  await assert.rejects(
    () => resolveCredentials({
      credentialFactory: async () => {
        throw new Error('Authentication failed: Could not find valid credentials.')
      },
    }),
    (error) => error instanceof IamAuthError
      && /requires credentials via agentarts-sdk createCredential\(\)/.test(error.message)
      && error.message.includes(`${AK_ENV}/${SK_ENV}`)
      && /Could not find valid credentials/.test(error.message),
  )
})

test('credentials without a key pair are reported', async () => {
  await assert.rejects(
    () => resolveCredentials({ credentialFactory: async () => ({ ak: '', sk: '' }) }),
    (error) => error instanceof IamAuthError && /requires credentials/.test(error.message),
  )
})

test('an SDK that cannot be loaded is logged and reported with a fixed message', async () => {
  const { warnings, log } = createLog()

  // The detail can contain local paths, so it goes to the log only.
  await assert.rejects(
    () => resolveCredentials({ loadCredentialModule: missingModule(), log }),
    (error) => error instanceof IamAuthError && error.message === 'the AgentArts SDK could not be loaded',
  )
  assert.equal(warnings.length, 1)
  assert.match(warnings[0], /Cannot find package/)

  const auth = new IamAuth({
    credentialFactory: createCredentialFactory().factory,
    loadSigner: missingModule(),
    log,
  })
  await assert.rejects(
    () => auth.authorize(REQUEST),
    (error) => error instanceof IamAuthError && error.message === 'the AgentArts SDK could not be loaded',
  )
  assert.equal(warnings.length, 2)
})

// ── Signature ──

test('the V11 signature carries the region and the signed request headers', async () => {
  const signed = []
  const module = createSignerDouble(signed)
  const headers = await new IamAuth({
    newRequestId: () => 'req-1',
    credentialFactory: async () => CREDENTIALS,
    loadSigner: async () => module,
  }).authorize(REQUEST)

  assert.equal(signed.length, 1)
  const [record] = signed
  assert.equal(record.ak, 'AKIDEXAMPLE')
  assert.equal(record.sk, 'SECRETEXAMPLE')
  assert.equal(record.region, 'cn-north-4')
  assert.equal(record.method, 'POST')
  assert.equal(record.path, '/v1/core/knowledge-bases/123/search')
  assert.equal(record.queryParams, null)
  assert.equal(record.headers.host, 'agentarts.cn-north-4.myhuaweicloud.com')
  assert.equal(record.headers['x-sdk-content-sha256'], 'UNSIGNED-PAYLOAD')
  assert.equal(record.headers['X-Security-Token'], 'STSTOKEN')
  assert.equal(record.headers['X-Client-Request-ID'], 'req-1')
  assert.equal(record.headers['content-type'], 'application/json')
  assert.match(headers.Authorization, /^V11-HMAC-SHA256 Credential=AKIDEXAMPLE\/cn-north-4\/apic/)
})

test('a credential without a token sends no security token header', async () => {
  const signed = []
  const auth = new IamAuth({
    credentialFactory: async () => ({ ak: 'AKIDEXAMPLE', sk: 'SECRETEXAMPLE' }),
    loadSigner: async () => createSignerDouble(signed),
  })

  await auth.authorize(REQUEST)

  assert.equal('X-Security-Token' in signed[0].headers, false)
})

test('a request without a region is refused before any credential lookup', async () => {
  const source = createCredentialFactory()
  const auth = new IamAuth({
    credentialFactory: source.factory,
    loadSigner: async () => createSignerDouble(),
  })

  await assert.rejects(
    () => auth.authorize({ ...REQUEST, region: '' }),
    (error) => error instanceof IamAuthError && /needs the region/.test(error.message),
  )
  assert.equal(source.calls.length, 0)
})

test('a malformed endpoint URL is refused as a typed auth failure', async () => {
  const auth = new IamAuth({
    credentialFactory: async () => CREDENTIALS,
    loadSigner: async () => createSignerDouble(),
  })

  await assert.rejects(
    () => auth.authorize({ ...REQUEST, url: 'not a URL' }),
    (error) => error instanceof IamAuthError && /not a valid URL/.test(error.message),
  )
})

test('the SDK V11 signer produces the AgentArts credential scope', async () => {
  const { createV11Signer } = await import('@huaweicloud/agentarts-sdk/sdk/utils/signer-v11')
  const signed = createV11Signer('AKIDEXAMPLE', 'SECRETEXAMPLE', 'cn-north-4').sign(
    'POST',
    '/v1/core/knowledge-bases/123/search',
    null,
    {
      host: 'agentarts.cn-north-4.myhuaweicloud.com',
      'content-type': 'application/json',
      'x-sdk-content-sha256': 'UNSIGNED-PAYLOAD',
      'X-Client-Request-ID': 'req-1',
    },
  )

  const authorization = Object.entries(signed).find(([key]) => key.toLowerCase() === 'authorization')?.[1]
  assert.match(
    authorization,
    /^V11-HMAC-SHA256 Credential=AKIDEXAMPLE\/\d{8}\/cn-north-4\/apic, SignedHeaders=/,
  )
  assert.match(signed['x-sdk-date'], /^\d{8}T\d{6}Z$/)
})

test('every request carries its own client request id', async () => {
  const seen = []
  const auth = new IamAuth({
    credentialFactory: createCredentialFactory().factory,
    loadSigner: async () => createSignerDouble(seen),
  })

  await auth.authorize(REQUEST)
  await auth.authorize(REQUEST)

  assert.equal(seen.length, 2)
  const first = seen[0].headers['X-Client-Request-ID']
  const second = seen[1].headers['X-Client-Request-ID']
  assert.notEqual(first, second)
  assert.match(first, /[0-9a-f-]{36}/)
})
