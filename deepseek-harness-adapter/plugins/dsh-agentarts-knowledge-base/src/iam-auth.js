/**
 * The IAM authentication for the AgentArts knowledge base OpenAPI.
 *
 * The data plane is IAM-protected and accepts AK/SK signing. The signing
 * credentials come from the AgentArts SDK credential chain
 * (`createCredential()`): the `HUAWEICLOUD_SDK_*` environment variables,
 * `~/.huaweicloud/credentials`, or the runtime metadata service, which returns
 * the temporary credentials of the runtime delegation. This is the credential
 * resolution `dsh-agentarts-skill` uses for OBS.
 *
 * The request signing is the SDK's own V11 signer (`createV11Signer`), the
 * signature the AgentArts data plane requires: `V11-HMAC-SHA256`, with the
 * region in the credential scope and the body sent as `UNSIGNED-PAYLOAD`.
 *
 * @module dsh-agentarts-knowledge-base/iam-auth
 */

import { randomUUID } from 'node:crypto'

/** The environment variables the SDK credential chain reads first; named in failure messages. */
export const AK_ENV = 'HUAWEICLOUD_SDK_AK'
export const SK_ENV = 'HUAWEICLOUD_SDK_SK'

/** No signing credentials are available, or the SDK could not be loaded. */
export class IamAuthError extends Error {
  constructor(message) {
    super(message)
    this.name = 'IamAuthError'
  }
}

function messageOf(error) {
  return error instanceof Error ? error.message : String(error)
}

/**
 * Build the failure message for missing signing credentials, followed by the
 * SDK's detail when there is one.
 *
 * @param {string} detail - the SDK's own description of what it looked for
 * @returns {string} the failure message
 */
function credentialsMissing(detail) {
  const guidance = `knowledge base search requires credentials via agentarts-sdk createCredential() or ${AK_ENV}/${SK_ENV}`
  return detail === '' ? guidance : `${guidance}: ${detail}`
}

/**
 * Report a failure of the SDK as a typed error.
 *
 * An SDK that cannot be loaded is a deployment defect. Its detail can contain
 * local paths, so it goes to the log and the error keeps a fixed message.
 *
 * @param {unknown} cause - the failure the SDK threw
 * @param {{warn: (message: string) => void}|undefined} log - receives the detail of an SDK that cannot be loaded
 * @returns {IamAuthError} the error to throw
 */
function sdkFailure(cause, log) {
  if (cause?.code === 'ERR_MODULE_NOT_FOUND' || cause?.code === 'MODULE_NOT_FOUND') {
    log?.warn(`the AgentArts SDK could not be loaded: ${messageOf(cause)}`)
    return new IamAuthError('the AgentArts SDK could not be loaded')
  }
  // The SDK's own message names the credential sources it looked at.
  return new IamAuthError(credentialsMissing(messageOf(cause)))
}

/** @returns {Promise<typeof import('@huaweicloud/agentarts-sdk/sdk/utils/metadata')>} the SDK module that provides `createCredential` */
async function loadCredentialModule() {
  return import('@huaweicloud/agentarts-sdk/sdk/utils/metadata')
}

/**
 * Resolve the signing credentials through the SDK credential chain.
 *
 * The chain is environment variables -> `~/.huaweicloud/credentials` -> runtime
 * metadata service. Credentials are resolved per request and never cached: the
 * temporary ones the metadata service returns expire.
 *
 * @param {object} [options]
  * @param {() => Promise<{ak?: string, sk?: string, securityToken?: string}>} [options.credentialFactory] - credential source; defaults to the SDK credential chain
 * @param {typeof loadCredentialModule} [options.loadCredentialModule] - module loader, for tests
 * @param {AbortSignal} [options.signal] - cancellation to check before starting the lookup
 * @param {{warn: (message: string) => void}} [options.log] - receives the detail when the SDK cannot be loaded
  * @returns {Promise<object>} the SDK credentials; the signer reads their ak/sk and optional securityToken
 * @throws {IamAuthError} when no credentials are available or the SDK cannot be loaded
 */
export async function resolveCredentials(options = {}) {
  const { credentialFactory, signal } = options
  const loadModule = options.loadCredentialModule ?? loadCredentialModule
  signal?.throwIfAborted()
  let credentials
  try {
    const createCredential = credentialFactory ?? (await loadModule()).createCredential
    signal?.throwIfAborted()
    credentials = await createCredential()
  } catch (cause) {
    signal?.throwIfAborted()
    throw sdkFailure(cause, options.log)
  }
  signal?.throwIfAborted()
  if (!credentials?.ak || !credentials?.sk) {
    throw new IamAuthError(credentialsMissing(''))
  }
  return credentials
}

/**
 * Load the SDK signer, reporting an SDK that cannot be loaded as a typed
 * failure.
 *
 * @param {() => Promise<{createV11Signer: Function}>} load - the signer loader
 * @param {{warn: (message: string) => void}|undefined} log - receives the detail when the SDK cannot be loaded
 * @returns {Promise<{createV11Signer: Function}>} the signer module
 * @throws {IamAuthError} when the module cannot be loaded
 */
async function loadSigner(load, log) {
  try {
    return await load()
  } catch (cause) {
    throw sdkFailure(cause, log)
  }
}

/** Signs knowledge base requests with the credentials the SDK credential chain provides. */
export class IamAuth {
  #newRequestId
  #credentialFactory
  #loadCredentialModule
  #loadSigner
  #log

  /**
   * @param {object} [options]
   * @param {() => string} [options.newRequestId] - client request id factory, for reproducible signatures
   * @param {() => Promise<{ak?: string, sk?: string, securityToken?: string}>} [options.credentialFactory] - credential source, for tests
   * @param {typeof loadCredentialModule} [options.loadCredentialModule] - module loader, for tests
   * @param {() => Promise<{createV11Signer: Function}>} [options.loadSigner] - signer loader, for tests
   * @param {{warn: (message: string) => void}} [options.log] - receives the detail when the SDK cannot be loaded
   */
  constructor(options = {}) {
    this.#newRequestId = options.newRequestId ?? (() => randomUUID())
    this.#credentialFactory = options.credentialFactory
    this.#loadCredentialModule = options.loadCredentialModule
    this.#loadSigner = options.loadSigner ?? (() => import('@huaweicloud/agentarts-sdk/sdk/utils/signer-v11'))
    this.#log = options.log
  }

  /**
   * Sign one request and return the headers to send.
   *
   * @param {object} request - the request to authenticate
   * @param {string} request.method - HTTP method
   * @param {string} request.url - absolute request URL
   * @param {string} request.region - region the endpoint belongs to; the V11 signature covers it
   * @param {Record<string, string>} [request.headers] - the caller's headers
   * @param {AbortSignal} [signal] - cancellation for the credential and signing steps
   * @returns {Promise<Record<string, string>>} the headers to send
   * @throws {IamAuthError} when no credentials or region are available, or the SDK cannot be loaded
   */
  async authorize(request, signal) {
    signal?.throwIfAborted()
    const region = typeof request.region === 'string' ? request.region.trim() : ''
    if (region === '') {
      throw new IamAuthError('a V11-HMAC-SHA256 signature needs the region of the endpoint')
    }
    const credentials = await resolveCredentials({
      credentialFactory: this.#credentialFactory,
      loadCredentialModule: this.#loadCredentialModule,
      log: this.#log,
      signal,
    })
    signal?.throwIfAborted()
    const { createV11Signer } = await loadSigner(this.#loadSigner, this.#log)
    signal?.throwIfAborted()
    let url
    try {
      url = new URL(request.url)
    } catch {
      // A malformed endpoint cannot be signed; report it as a typed auth failure.
      throw new IamAuthError(`the knowledge base endpoint is not a valid URL: ${request.url}`)
    }
    // The SDK signs the headers it is given, so the request must send exactly
    // these: `host` and the payload marker are part of the V11 scope, and a
    // temporary credential also carries its token.
    const headers = {
      ...(request.headers ?? {}),
      host: url.host,
      'x-sdk-content-sha256': 'UNSIGNED-PAYLOAD',
      'X-Client-Request-ID': this.#newRequestId(),
    }
    const token = credentials.securityToken ?? credentials.security_token
    if (typeof token === 'string' && token !== '') headers['X-Security-Token'] = token
    // The data plane signs an empty canonical query line, so the query string
    // is not part of the signature and the signer receives no query parameters.
    return createV11Signer(credentials.ak, credentials.sk, region)
      .sign(request.method, url.pathname, null, headers)
  }
}
