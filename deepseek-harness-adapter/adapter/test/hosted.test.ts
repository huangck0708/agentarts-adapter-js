import { on, once } from 'node:events'
import { mkdir, mkdtemp, realpath, rm, symlink } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { AgentArtsRuntimeContext, FileProtocolStorage } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { expect, it, vi } from 'vitest'
import WebSocketClient from 'ws'
import { startHostedHarness } from '../src/app.js'
import { loadHostedDshConfig } from '../src/acp-config.js'
import { DshRunner } from '../src/dsh.js'
import { ManagedChatSessions, managedChatSessionKey } from '../src/managed-chat-sessions.js'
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
        const ws = new WebSocketClient('ws://127.0.0.1:' + port + '/ws', {
            headers: { 'X-HW-AgentGateway-Workload-Access-Token': 'identity-wat' },
        })
        await once(ws, 'open')
        const frames = on(ws, 'message', { signal: AbortSignal.timeout(5000) })
        ws.send(JSON.stringify({ prompt: 'from another harness' }))
        for await (const [data] of frames) {
            const frame = JSON.parse(String(data))
            if (frame.type !== 'final') continue
            expect(frame.text).toBe('from another harness')
            break
        }
        expect(receivedTokens).toEqual(['identity-wat'])
        const base = 'http://127.0.0.1:' + port
        expect((await fetch(base + '/invocations', { method: 'POST', body: '{' })).status).toBe(404)
        expect((await fetch(base + '/invocations')).status).toBe(404)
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

it('binds Managed Chat to the physical workspace and preserves a selected subdirectory on continuation', async () => {
    const dir = await mkdtemp(join(tmpdir(), 'hosted-workspace-'))
    const workspace = join(dir, 'workspace')
    const alias = join(dir, 'alias')
    const project = join(workspace, 'project')
    const linkType = process.platform === 'win32' ? 'junction' : 'dir'
    const fakeAcp = fileURLToPath(new URL('../../runtime/test/fixtures/fake-acp.mjs', import.meta.url))
    let runner: DshRunner | undefined
    try {
        await mkdir(project, { recursive: true })
        await symlink(workspace, alias, linkType)
        const other = join(dir, 'other')
        const outside = join(workspace, 'outside')
        await mkdir(other)
        await symlink(other, outside, linkType)
        const config = await loadHostedDshConfig({
            DSH_ACP_COMMAND: process.execPath, DSH_ACP_ARGS: `"${fakeAcp}"`,
            DSH_AGENT_CWD: alias, AGENTRUN_DIR: dir,
        })
        const dsh = runner = new DshRunner(config)
        const principal = { tenantId: 'tenant', subject: 'client' }
        const signal = new AbortController().signal
        const request = { principal, sessionId: 'root', requestId: 'first', query: 'hello' }
        const first = await (await dsh.runManagedTurn(request, signal)).result
        const canonical = await realpath(workspace)
        expect(first).toMatchObject({ ok: true, cwd: canonical })
        expect(await dsh.getManagedSession(principal, 'root')).toMatchObject({ cwd: canonical })

        const continued = await dsh.runManagedTurn({ ...request, requestId: 'second', cwd: alias }, signal)
        expect(await continued.result).toMatchObject({ ok: true, cwd: canonical, acpSessionId: first.acpSessionId })
        await expect(dsh.runManagedTurn({ ...request, requestId: 'third', cwd: project }, signal))
            .rejects.toMatchObject({ code: 'session_cwd_mismatch', statusCode: 409 })
        await expect(dsh.runManagedTurn({ ...request, sessionId: 'outside', cwd: outside }, signal))
            .rejects.toMatchObject({ statusCode: 400 })

        const inProject = await (await dsh.runManagedTurn({ ...request, sessionId: 'subdir', cwd: project }, signal)).result
        const continuedProject = await dsh.runManagedTurn({ ...request, sessionId: 'subdir', requestId: 'again' }, signal)
        expect(await continuedProject.result).toMatchObject({
            ok: true, cwd: await realpath(project), acpSessionId: inProject.acpSessionId,
        })

        const sessions = new ManagedChatSessions(new FileProtocolStorage(join(dir, '.agentarts-managed-chat')))
        const previous = { ...request, sessionId: 'saved-alias', cwd: canonical }
        await sessions.bind(managedChatSessionKey(principal, previous.sessionId), { acpSessionId: 'saved-acp', cwd: alias })
        const resumed = await dsh.runManagedTurn(previous, signal)
        expect(await resumed.result).toMatchObject({ ok: true, cwd: canonical, acpSessionId: 'saved-acp' })
    } finally {
        await runner?.dispose()
        await rm(dir, { recursive: true, force: true })
    }
})

it.each(['HTTP', 'WebSocket'])('bootstraps deployment credentials from the first %s turn', async transport => {
    const dir = await mkdtemp(join(tmpdir(), 'hosted-dsh-'))
    vi.stubEnv('AGENTARTS_EVENT_STORAGE_DIR', dir)
    for (const name of ['AGENTARTS_PROTOCOL_PUBLIC_ORIGIN']) {
        vi.stubEnv(name, '')
    }
    const token = 'test-protocol-token-with-32-bytes-minimum'
    vi.stubEnv('AGENTARTS_PROTOCOL_TOKEN', token)
    vi.stubEnv('AGENTARTS_PROTOCOL_STORAGE_DIR', dir)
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
        AGENTRUN_DIR: dir,
    }, { resolveApiKey })
    const dsh = new DshRunner(config)
    const service = startHostedHarness(dsh, { ...config, host: '127.0.0.1', port: 0 })
    try {
        await once(service.main, 'listening')
        const port = (service.main.address() as { port: number }).port
        const base = `http://127.0.0.1:${port}`
        const invoke = (query: string, wat?: string, session = 'retry') => fetch(`${base}/v1/chat/completions`, {
            method: 'POST',
            headers: { 'content-type': 'application/json', authorization: `Bearer ${token}`,
                'x-hw-agentarts-session-id': session, ...(wat ? { [watHeader]: wat } : {}) },
            body: JSON.stringify({ query }),
        })

        expect(await (await fetch(`${base}/ping`)).json()).toMatchObject({ status: 'Healthy' })
        expect(dsh.runtime.ready).toBe(false)
        const missing = await invoke('hello')
        expect(missing.status).toBe(401)
        expect(await missing.json()).toMatchObject({ code: 401 })
        expect(resolveApiKey).not.toHaveBeenCalled()

        const failed = await invoke('hello', 'rejected-wat')
        expect(failed.status).toBe(502)
        const failure = await failed.text()
        expect(JSON.parse(failure)).toMatchObject({ code: 502 })
        expect(failure).not.toContain('rejected-wat')
        expect(dsh.runtime.ready).toBe(false)

        if (transport === 'HTTP') {
            const runTurn = vi.spyOn(dsh, 'runManagedTurn')
            const concurrent = Promise.all([
                invoke('hello', 'request-wat'),
                invoke('hello', 'second-wat', 'other'),
            ])
            void concurrent.catch(() => {})
            await vi.waitFor(() => expect(runTurn).toHaveBeenCalledTimes(2))
            expect(resolveApiKey).toHaveBeenCalledTimes(2)
            releaseCredentials()
            for (const response of await concurrent) {
                expect(response.status).toBe(200)
                expect(await response.text()).toContain('event: chat.final')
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

        expect(await (await invoke('next turn')).text()).toContain('event: chat.final')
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
