/**
 * Unit tests for the IAM authentication.
 *
 * Signing credentials come from the AgentArts SDK credential chain, the same
 * resolution `dsh-skill-obs` uses for OBS, and are resolved again for every
 * request.
 */

import test from 'node:test'
import assert from 'node:assert/strict'

import { IamAuth, IamAuthError, resolveCredentials, AK_ENV, SK_ENV } from '../src/iam-auth.js'

const REQUEST = {
  method: 'POST',
  url: 'https://agentarts.cn-north-4.myhuaweicloud.com/v1/core/knowledge-bases/123/search',
  headers: { 'content-type': 'application/json' },
  body: '{"query":"q"}',
}

/** Shaped like the credentials the SDK chain returns. */
const CREDENTIALS = { ak: 'AKIDEXAMPLE', sk: 'SECRETEXAMPLE', securityToken: 'STSTOKEN' }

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
    loadSigner: async () => ({ signRequest: async (_method, _url, headers) => headers }),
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
    loadSigner: async () => ({ signRequest: async (_m, _u, headers) => headers }),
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

test('the signed request matches the AgentArts SDK signer byte for byte', async () => {
  // A fixed date makes the signature reproducible; the expected value is the
  // one the SDK itself produces for the same request. The credentials mirror
  // the SDK's credential object: the key pair and the token are fields that
  // the signer reads through getAk()/getSk() and `securityToken`.
  const sdkCredentials = {
    ak: 'AKIDEXAMPLE',
    sk: 'SECRETEXAMPLE',
    securityToken: 'STSTOKEN',
    getAk() {
      return this.ak
    },
    getSk() {
      return this.sk
    },
  }
  const auth = new IamAuth({ newRequestId: () => 'req-1', credentialFactory: async () => sdkCredentials })

  const headers = await auth.authorize({
    ...REQUEST,
    headers: { ...REQUEST.headers, 'X-Sdk-Date': '20261208T120000Z' },
  })

  assert.equal(
    headers.Authorization,
    'SDK-HMAC-SHA256 Access=AKIDEXAMPLE, SignedHeaders=content-type;host;x-client-request-id;'
    + 'x-sdk-content-sha256;x-sdk-date, Signature=d7203a051d40e36249d6a88acbe58b32507feedaae0e4e772f9891591bd65b9b',
  )
  assert.equal(headers['X-Sdk-Content-Sha256'], 'cf11c31927352aeaa5b9ef86ce8f95a954bcd8e6a415f8cd3922101d92dba903')
  assert.equal(headers['X-Security-Token'], 'STSTOKEN')
})

test('every request carries its own client request id', async () => {
  const seen = []
  const auth = new IamAuth({
    credentialFactory: createCredentialFactory().factory,
    loadSigner: async () => ({
      signRequest: async (_method, _url, headers) => {
        seen.push(headers['X-Client-Request-ID'])
        return headers
      },
    }),
  })

  await auth.authorize(REQUEST)
  await auth.authorize(REQUEST)

  assert.equal(seen.length, 2)
  assert.notEqual(seen[0], seen[1])
  assert.match(seen[0], /[0-9a-f-]{36}/)
})
