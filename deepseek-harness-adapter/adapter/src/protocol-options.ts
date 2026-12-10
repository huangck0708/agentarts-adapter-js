import { createHash, timingSafeEqual } from 'node:crypto'
import { FileProtocolStorage, type ProtocolAuthenticator } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { ExecuteProtocolTurn } from '@agentarts/harness-dsh-shared'
import type { HarnessEvent, HarnessRunner } from './runner.js'

export function createProtocolAuthenticator(env: NodeJS.ProcessEnv): ProtocolAuthenticator {
    const token = env.AGENTARTS_PROTOCOL_TOKEN
    if (!token) return () => null
    if (Buffer.byteLength(token) < 32) throw new Error('AGENTARTS_PROTOCOL_TOKEN must contain at least 32 bytes')
    const expected = Buffer.from('Bearer ' + token)
    return ({ headers }) => {
        const value = Buffer.from(typeof headers.authorization === 'string' ? headers.authorization : '')
        return value.length === expected.length && timingSafeEqual(value, expected)
            ? { tenantId: 'deployment', subject: 'protocol-client' } : null
    }
}

export function createProtocolOptions(runner: HarnessRunner, env: NodeJS.ProcessEnv) {
    const authenticate = createProtocolAuthenticator(env)
    const key = env.AGENTARTS_PROTOCOL_STORAGE_KEY
    if (key !== undefined && !/^[\da-f]{64}$/i.test(key)) throw new Error('Invalid AGENTARTS_PROTOCOL_STORAGE_KEY')
    const storage = new FileProtocolStorage(env.AGENTARTS_PROTOCOL_STORAGE_DIR ?? '.agentarts-protocol',
        key ? { encryptionKey: Buffer.from(key, 'hex') } : {})
    const allowedOrigins = env.AGENTARTS_PROTOCOL_ORIGINS?.split(',').map(value => value.trim()).filter(Boolean)
    const execute: ExecuteProtocolTurn = (principal, id, prompt, signal, publish) =>
        executeTurn(runner, sessionKey(principal, id), prompt, signal, publish)
    return { authenticate, storage, allowedOrigins, executeTurn: execute }
}

export type ProtocolOptions = ReturnType<typeof createProtocolOptions>

function sessionKey(principal: { tenantId: string; subject: string }, id: string) {
    return createHash('sha256').update(JSON.stringify([principal.tenantId, principal.subject, id])).digest('hex')
}

async function executeTurn(runner: HarnessRunner, sessionId: string, prompt: string, signal: AbortSignal,
    publish: (event: HarnessEvent) => void | Promise<void>) {
    if (!prompt.trim()) throw new Error('A user text message is required')
    const turn = await runner.runTurn({ sessionId, prompt }, signal)
    try {
        for await (const event of turn.events) {
            if (signal.aborted) break
            await publish(event)
        }
        const result = await turn.result
        if (!result.ok && !signal.aborted) throw new Error(result.error?.message ?? result.stopReason)
        return result
    } finally {
        turn.cancel()
        await turn.result
    }
}
