import { AgentArtsRuntimeContext, JsonResponse, type RequestContext } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { AcpRuntime, handleAction, normalizePayload, project, RuntimeError, toRuntimeError } from '@agentarts/harness-dsh-runtime'
import type { HostedDshConfig } from './acp-config.js'
import { waitForCredentialSetup } from './credential.js'
import type { HarnessRequest, HarnessRunner } from './runner.js'

export class DshRunner implements HarnessRunner {
    readonly runtime: AcpRuntime
    private prepareCredentials: HostedDshConfig['prepareCredentials']
    private credentialSetup?: Promise<void>
    private readonly shutdown = new AbortController()

    constructor({ prepareCredentials, ...config }: HostedDshConfig) {
        this.prepareCredentials = prepareCredentials
        this.runtime = new AcpRuntime(config)
    }

    async start() {
        if (!this.prepareCredentials) await this.runtime.start()
    }

    // A deployment waiting for its first authenticated turn must be able to receive it.
    get ready() { return !this.shutdown.signal.aborted && (this.prepareCredentials !== undefined || this.runtime.ready) }

    dispose() {
        this.shutdown.abort(new RuntimeError('runtime is shutting down', { code: 'shutting_down', statusCode: 503 }))
        return this.runtime.dispose()
    }

    async manage(action: string, body: Record<string, unknown>, context?: RequestContext) {
        // Listing starts the ACP child. Its launch environment must already contain the resolved keys.
        if (this.prepareCredentials && ['list', 'list_sessions', 'sessions'].includes(action)) {
            return new JsonResponse({ statusCode: 503, content: { error: {
                code: 'credentials_pending', message: 'Run a turn with a workload access token before listing sessions',
            } } })
        }
        return handleAction(this.runtime, action, body, context)
    }

    async runTurn(request: HarnessRequest, signal?: AbortSignal) {
        let input
        try {
            input = normalizePayload({ ...request.options, ...request })
        } catch (cause) {
            throw new RuntimeError(cause instanceof Error ? cause.message : 'Invalid turn request',
                { code: 'invalid_request', statusCode: 400, cause })
        }
        await this.ensureCredentials(signal)
        const turn = await this.runtime.runTurn(input, signal).catch(error => { throw toRuntimeError(error) })
        return {
            ...turn,
            events: (async function* () {
                for await (const event of turn.events) {
                    if (event.type !== 'error' && event.type !== 'run_finished') yield project(event)
                }
            })(),
        }
    }

    private async ensureCredentials(signal?: AbortSignal): Promise<void> {
        if (!this.prepareCredentials) return
        this.shutdown.signal.throwIfAborted()
        const cancelled = () => new RuntimeError('round cancelled before prompt', { code: 'cancelled', statusCode: 499 })
        if (signal?.aborted) throw cancelled()

        const workloadAccessToken = AgentArtsRuntimeContext.getWorkloadAccessToken()
        if (!workloadAccessToken) {
            throw new RuntimeError('A workload access token is required to resolve deployment credentials', {
                code: 'missing_workload_access_token', statusCode: 401,
            })
        }
        // Concurrent authenticated turns share the attempt. A failed attempt leaves the next turn free to retry.
        this.credentialSetup ??= this.prepareCredentials(workloadAccessToken, this.shutdown.signal)
            .then(config => {
                this.shutdown.signal.throwIfAborted()
                Object.assign(this.runtime.config, config)
                this.prepareCredentials = undefined
            })
            .finally(() => { this.credentialSetup = undefined })

        try {
            if (signal) await waitForCredentialSetup(this.credentialSetup, signal)
            else await this.credentialSetup
        } catch (error) {
            if (signal?.aborted) throw cancelled()
            throw error
        }
    }
}
