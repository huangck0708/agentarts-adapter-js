import { on, once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { AgentArtsRuntimeContext } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { expect, it, vi } from 'vitest'
import WebSocketClient from 'ws'
import { startHostedHarness } from '../src/app.js'
import { loadHostedDshConfig } from '../src/acp-config.js'
import { DshRunner } from '../src/dsh.js'
import type { HarnessRunner } from '../src/runner.js'

it('hosts a non-DSH runner and shuts it down once with an idle websocket', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'hosted-runner-'))
    vi.stubEnv('AGENTARTS_EVENT_STORAGE_DIR', dir)
    for (const name of ['AGENTARTS_PROTOCOL_TOKEN', 'A2A_PORT', 'AGENTARTS_PROTOCOL_PUBLIC_ORIGIN', 'AGENTARTS_PROTOCOL_STORAGE_DIR']) {
        vi.stubEnv(name, '')
    }
    const dispose = vi.fn(async () => {})
    const receivedTokens: Array<string | null> = []
    const runner: HarnessRunner = { ready: true, async start() {}, dispose,
        async runTurn(request) {
            receivedTokens.push(AgentArtsRuntimeContext.getWorkloadAccessToken())
            return { events: (async function* () {})(), cancel() {},
                result: Promise.resolve({ ok: true, sessionId: request.sessionId, output: request.prompt, stopReason: 'end_turn', error: null }) }
        },
    }
    const service = startHostedHarness(runner, { host: '127.0.0.1', port: 0, maxConcurrency: 1 })
    try {
        await once(service.main, 'listening')
        const port = (service.main.address() as { port: number }).port
        const ws = new WebSocket('ws://127.0.0.1:' + port + '/ws')
        await once(ws, 'open')
        const invoke = (headers: Record<string, string> = {}) => fetch('http://127.0.0.1:' + port + '/invocations', {
            method: 'POST', headers: { 'content-type': 'application/json', ...headers },
            body: JSON.stringify({ prompt: 'from another harness', stream: false }),
        })
        const withWat = await invoke({ 'X-HW-AgentGateway-Workload-Access-Token': 'identity-wat' })
        expect(withWat.headers.has('X-HW-AgentGateway-Workload-Access-Token')).toBe(false)
        expect(await withWat.json()).toMatchObject({ output: 'from another harness' })
        expect(await (await invoke()).json()).toMatchObject({ output: 'from another harness' })
        expect(receivedTokens).toEqual(['identity-wat', null])
        await Promise.all([service.stop(), service.stop()])
        expect(dispose).toHaveBeenCalledTimes(1)
    } finally {
        await service.stop()
        vi.unstubAllEnvs()
        await rm(dir, { recursive: true, force: true })
    }
})

it('passes the disabled token stream setting to hosted ACP with the stream bundle enabled', async () => {
    const fakeAcp = fileURLToPath(new URL('../../runtime/test/fixtures/fake-acp.mjs', import.meta.url))
    const config = await loadHostedDshConfig({
        DSH_ACP_COMMAND: process.execPath,
        DSH_ACP_ARGS: `"${fakeAcp}"`,
        DSH_ACP_CHILD_ENV: '{"DSH_ACP_TOKEN_STREAM":"1","FAKE_ACP_EXPECT_TOKEN_STREAM":"0"}',
        DSH_ACP_TOKEN_STREAM: '0',
        DSH_CLOUD_PERF: 'stream',
        agent_metadata: '{"model_config":{"name":"fixture-model","api_key":"fixture-model-key"}}',
    })
    const runner = new DshRunner(config)
    try {
        await runner.start()
        expect(runner.runtime.ready).toBe(true)
    } finally {
        await runner.dispose()
    }
})

it.each(['HTTP', 'WebSocket'])('bootstraps deployment credentials from the first %s turn', async transport => {
    const dir = await mkdtemp(join(tmpdir(), 'hosted-dsh-'))
    vi.stubEnv('AGENTARTS_EVENT_STORAGE_DIR', dir)
    for (const name of ['AGENTARTS_PROTOCOL_TOKEN', 'A2A_PORT', 'AGENTARTS_PROTOCOL_PUBLIC_ORIGIN', 'AGENTARTS_PROTOCOL_STORAGE_DIR']) {
        vi.stubEnv(name, '')
    }
    const watHeader = 'X-HW-AgentGateway-Workload-Access-Token'
    const fakeAcp = fileURLToPath(new URL('../../runtime/test/fixtures/fake-acp.mjs', import.meta.url))
    let releaseCredentials!: () => void
    const credentialsReady = new Promise<void>(resolve => { releaseCredentials = resolve })
    const resolveApiKey = vi.fn(async (_provider: string, wat: string) => {
        if (wat === 'rejected-wat') throw new Error('upstream details for rejected-wat')
        if (transport === 'HTTP') await credentialsReady
        return 'fixture-model-key'
    })
    const config = await loadHostedDshConfig({
        DSH_ACP_COMMAND: process.execPath,
        DSH_ACP_ARGS: `"${fakeAcp}"`,
        DSH_ACP_CHILD_ENV: '{"FAKE_ACP_EXPECT_MODEL_API_KEY":"fixture-model-key"}',
        agent_metadata: '{"model_config":{"credential_provider_name":"model-provider"}}',
    }, { resolveApiKey })
    const dsh = new DshRunner(config)
    const service = startHostedHarness(dsh, { ...config, host: '127.0.0.1', port: 0 },
        (action, body, context) => dsh.manage(action, body, context))
    try {
        await once(service.main, 'listening')
        const port = (service.main.address() as { port: number }).port
        const base = `http://127.0.0.1:${port}`
        const invoke = (payload: Record<string, unknown>, wat?: string) => fetch(`${base}/invocations`, {
            method: 'POST',
            headers: { 'content-type': 'application/json', ...(wat ? { [watHeader]: wat } : {}) },
            body: JSON.stringify({ stream: false, ...payload }),
        })

        expect(await (await fetch(`${base}/ping`)).json()).toMatchObject({ status: 'Healthy' })
        expect(dsh.runtime.ready).toBe(false)
        const listBeforeTurn = await invoke({ action: 'list' }, 'unused-wat')
        expect(listBeforeTurn.status).toBe(503)
        expect(await listBeforeTurn.json()).toMatchObject({ error: { code: 'credentials_pending' } })
        const missing = await invoke({ prompt: 'hello', workloadAccessToken: 'body-is-not-a-header' })
        expect(missing.status).toBe(401)
        expect(await missing.json()).toMatchObject({ error: { code: 'missing_workload_access_token' } })
        expect(resolveApiKey).not.toHaveBeenCalled()

        const failed = await invoke({ prompt: 'hello', sessionId: 'retry', eventId: 'id-1' }, 'rejected-wat')
        expect(failed.status).toBe(502)
        const failure = await failed.text()
        expect(failure).toContain('credential_resolution_failed')
        expect(failure).not.toContain('rejected-wat')
        expect(dsh.runtime.ready).toBe(false)

        if (transport === 'HTTP') {
            const runTurn = vi.spyOn(dsh, 'runTurn')
            const concurrent = Promise.all([
                invoke({ prompt: 'hello', sessionId: 'retry', eventId: 'id-1' }, 'request-wat'),
                invoke({ prompt: 'hello', sessionId: 'other' }, 'second-wat'),
            ])
            void concurrent.catch(() => {})
            await vi.waitFor(() => expect(runTurn).toHaveBeenCalledTimes(2))
            expect(resolveApiKey).toHaveBeenCalledTimes(2)
            releaseCredentials()
            for (const response of await concurrent) {
                expect(response.status).toBe(200)
                expect(await response.json()).toMatchObject({ output: 'Hello' })
                expect(response.headers.has(watHeader)).toBe(false)
            }
        } else {
            const socket = new WebSocketClient(`ws://127.0.0.1:${port}/ws`, { headers: { [watHeader]: 'request-wat' } })
            await once(socket, 'open')
            const messages = on(socket, 'message', { signal: AbortSignal.timeout(5000) })
            socket.send(JSON.stringify({ prompt: 'hello' }))
            let terminal
            for await (const [data] of messages) {
                const frame = JSON.parse(String(data))
                if (frame.type === 'error' || frame.type === 'final') {
                    terminal = frame
                    break
                }
            }
            expect(terminal).toMatchObject({ type: 'final', text: 'Hello' })
            socket.close()
        }

        expect(await (await invoke({ prompt: 'next turn' })).json()).toMatchObject({ output: 'Hello' })
        expect((await invoke({ action: 'list' })).status).toBe(200)
        expect(resolveApiKey.mock.calls).toEqual([
            ['model-provider', 'rejected-wat', expect.any(AbortSignal)],
            ['model-provider', expect.stringMatching(/^(request|second)-wat$/), expect.any(AbortSignal)],
        ])
    } finally {
        releaseCredentials()
        await service.stop()
        vi.unstubAllEnvs()
        await rm(dir, { recursive: true, force: true })
    }
})
