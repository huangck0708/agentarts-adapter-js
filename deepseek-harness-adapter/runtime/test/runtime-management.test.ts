import { fileURLToPath } from 'node:url'
import { mkdtempSync, rmSync } from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'

import { AcpClient } from '../src/acp-client.js'
import { AcpRuntime } from '../src/runtime.js'
import { loadConfig } from '../src/config.js'
import { TurnControlClient } from '../src/turn-control.js'
import type { RuntimeConfig } from '../src/types.js'

const fixture = fileURLToPath(new URL('./fixtures/fake-acp.mjs', import.meta.url))
const dirs: string[] = []

function config(overrides: Partial<RuntimeConfig> = {}): RuntimeConfig {
    const workspace = mkdtempSync(path.join(os.tmpdir(), 'acp-manage-'))
    dirs.push(workspace)
    return {
        ...loadConfig({
            DSH_ACP_COMMAND: process.execPath,
            DSH_ACP_ARGS: fixture,
            DSH_AGENT_CWD: workspace,
            DSH_ACP_PERMISSION_MODE: 'allow',
        }),
        ...overrides,
    }
}

function workspace(): string {
    const directory = mkdtempSync(path.join(os.tmpdir(), 'acp-other-'))
    dirs.push(directory)
    return directory
}

afterEach(() => {
    for (const directory of dirs.splice(0)) {
        rmSync(directory, { recursive: true, force: true })
    }
})

describe('ACP runtime management actions', () => {
    it('lists resumable sessions through the ACP client', async () => {
        const runtime = new AcpRuntime(config())
        try {
            const turn = await runtime.runTurn({ sessionId: 'listed', prompt: 'hi', stream: false })
            await turn.result
            const listed = await runtime.listSessions()
            expect(listed.sessions).toHaveLength(1)
            expect(listed.sessions[0]).toMatchObject({
                sessionId: expect.any(String),
                cwd: expect.any(String),
            })
        } finally {
            await runtime.dispose()
        }
    })

    it('closes a session once and reports unknown keys', async () => {
        const runtime = new AcpRuntime(config())
        try {
            const turn = await runtime.runTurn({ sessionId: 'closing', prompt: 'hi', stream: false })
            await turn.result
            expect(await runtime.closeSession('closing')).toBe(true)
            expect(await runtime.closeSession('closing')).toBe(false)
            expect(runtime.sessionsCount).toBe(0)
        } finally {
            await runtime.dispose()
        }
    })

    it('closes a session during control preparation without dispatching an ACP prompt', async () => {
        const runtime = new AcpRuntime(config(), true)
        const preparing = Promise.withResolvers<{ signal: AbortSignal; session: string; run: string }>()
        const resume = Promise.withResolvers<void>()
        const prompt = vi.spyOn(AcpClient.prototype, 'prompt')
        const control = vi.spyOn(TurnControlClient.prototype, 'request').mockImplementation(
            async (command, session, run, signal) => {
                if (command === 'prepare') {
                    preparing.resolve({ signal: signal!, session, run })
                    await resume.promise
                }
                return { ok: true }
            },
        )
        try {
            const turn = runtime.runTurn({ sessionId: 'closing', prompt: 'hi' }, undefined, { turnControl: true })
            const cancelled = expect(turn).rejects.toMatchObject({ code: 'cancelled' })
            const { signal, session, run } = await preparing.promise
            expect(await runtime.closeSession('closing')).toBe(true)
            expect(signal.aborted).toBe(true)
            resume.resolve()
            await cancelled
            expect(control).toHaveBeenCalledWith('release', session, run)
            expect(prompt).not.toHaveBeenCalled()
            expect(runtime.sessionsCount).toBe(0)
        } finally {
            resume.resolve()
            control.mockRestore()
            prompt.mockRestore()
            await runtime.dispose()
        }
    })

    it('applies model, reasoning and arbitrary config options', async () => {
        const runtime = new AcpRuntime(config())
        try {
            const turn = await runtime.runTurn({ sessionId: 'configured', prompt: 'hi', stream: false })
            await turn.result
            const applied = await runtime.setConfig('configured', {
                model: 'deepseek-chat',
                reasoningEffort: 'high',
                configOptions: [{ configId: 'temperature', value: '0.2' }],
            })
            expect(applied).toEqual({
                sessionId: 'configured',
                applied: ['model', 'reasoning_effort', 'temperature'],
            })
            await expect(
                runtime.setConfig('missing', { model: 'deepseek-chat' }),
            ).rejects.toMatchObject({ code: 'session_not_found', statusCode: 404 })
        } finally {
            await runtime.dispose()
        }
    })

    it('cancels only an in-flight turn', async () => {
        const runtime = new AcpRuntime(config())
        try {
            expect(runtime.cancelSession('idle')).toBe(false)
            const turn = await runtime.runTurn({ sessionId: 'cancel-me', prompt: 'hang' })
            expect(runtime.cancelSession('cancel-me')).toBe(true)
            expect(await turn.result).toMatchObject({ ok: false, stopReason: 'cancelled' })
        } finally {
            await runtime.dispose()
        }
    })

    it('rejects a different cwd for an existing session', async () => {
        const runtime = new AcpRuntime(config())
        try {
            const turn = await runtime.runTurn({ sessionId: 'pinned', prompt: 'hi', stream: false })
            await turn.result
            await expect(
                runtime.runTurn({ sessionId: 'pinned', prompt: 'hi', cwd: workspace() }),
            ).rejects.toMatchObject({ code: 'session_cwd_mismatch', statusCode: 409 })
        } finally {
            await runtime.dispose()
        }
    })

    it('refuses new turns after dispose and disposes idempotently', async () => {
        const runtime = new AcpRuntime(config())
        await runtime.dispose()
        await runtime.dispose()
        await expect(
            runtime.runTurn({ sessionId: 'late', prompt: 'hi' }),
        ).rejects.toMatchObject({ code: 'shutting_down', statusCode: 503 })
    })
})

describe('session resume', () => {
    it('does not replace a persisted binding if the ACP session is no longer available', async () => {
        const settings = config()
        const runtime = new AcpRuntime(settings)
        const created = vi.spyOn(AcpClient.prototype, 'newSession')
        const store = {
            get: vi.fn(async () => ({ acpSessionId: 'missing-persisted-session', cwd: settings.workspaceCwd })),
            bind: vi.fn(async () => {}),
        }
        try {
            await expect(runtime.runTurn({ sessionId: 'managed-session', prompt: 'hi' }, undefined, { sessionStore: store }))
                .rejects.toMatchObject({ code: 'session_not_found' })
            expect(created).not.toHaveBeenCalled()
            expect(store.bind).not.toHaveBeenCalled()
        } finally {
            created.mockRestore()
            await runtime.dispose()
        }
    })

    it('closes an unbound ACP session if saving its association fails', async () => {
        const runtime = new AcpRuntime(config())
        const close = vi.spyOn(AcpClient.prototype, 'closeSession')
        const store = {
            get: vi.fn(async () => undefined),
            bind: vi.fn(async () => { throw new Error('session storage failure') }),
        }
        try {
            await expect(runtime.runTurn({ sessionId: 'managed-session', prompt: 'hi' }, undefined, { sessionStore: store }))
                .rejects.toThrow('session storage failure')
            expect(close).toHaveBeenCalledWith('fake-1')
            expect(runtime.sessionsCount).toBe(0)
        } finally {
            close.mockRestore()
            await runtime.dispose()
        }
    })

    it('reattaches the requested persisted session without creating a new one', async () => {
        const runtime = new AcpRuntime(config())
        const created = vi.spyOn(AcpClient.prototype, 'newSession')
        try {
            const turn = await runtime.runTurn({
                sessionId: 'app-resume',
                acpSessionId: 'resumed-1',
                prompt: 'hi',
            })
            const events: Array<Record<string, unknown>> = []
            for await (const event of turn.events) events.push(event as Record<string, unknown>)
            const result = await turn.result

            expect(result).toMatchObject({ ok: true, acpSessionId: 'resumed-1' })
            expect(events.find((event) => event.type === 'session')).toMatchObject({
                acpSessionId: 'resumed-1',
                sessionId: 'app-resume',
            })
            // Text deltas only route when byAcp was keyed by the resumed id.
            expect(events.some((event) => event.type === 'text_delta')).toBe(true)
            expect(created).not.toHaveBeenCalled()
            expect(runtime.sessionsCount).toBe(1)
        } finally {
            created.mockRestore()
            await runtime.dispose()
        }
    })

    it('maps the DSH resume failures onto the runtime error contract', async () => {
        const runtime = new AcpRuntime(config())
        try {
            await expect(
                runtime.runTurn({ sessionId: 'a', acpSessionId: 'wrong-cwd-1', prompt: 'hi' }),
            ).rejects.toMatchObject({ code: 'session_cwd_mismatch', statusCode: 409 })
            await expect(
                runtime.runTurn({ sessionId: 'b', acpSessionId: 'missing-1', prompt: 'hi' }),
            ).rejects.toMatchObject({ code: 'session_not_found', statusCode: 404 })
            await expect(
                runtime.runTurn({ sessionId: 'c', acpSessionId: 'busy-1', prompt: 'hi' }),
            ).rejects.toMatchObject({ code: 'session_conflict', statusCode: 409 })
            expect(runtime.sessionsCount).toBe(0)
        } finally {
            await runtime.dispose()
        }
    })

    it('reports a new ACP session without an id as an upstream error', async () => {
        const runtime = new AcpRuntime(config())
        const created = vi
            .spyOn(AcpClient.prototype, 'newSession')
            .mockResolvedValue({ sessionId: '', configOptions: [] })
        try {
            await expect(
                runtime.runTurn({ sessionId: 'no-id', prompt: 'hi' }),
            ).rejects.toMatchObject({ code: 'acp_error', statusCode: 502 })
            expect(runtime.sessionsCount).toBe(0)
        } finally {
            created.mockRestore()
            await runtime.dispose()
        }
    })
})
