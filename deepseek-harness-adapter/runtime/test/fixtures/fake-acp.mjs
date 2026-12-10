#!/usr/bin/env node
/**
 * Minimal ACP fixture: initialize, session/new, session/prompt.
 * Emits token-marked chunks followed by the committed block, then end_turn.
 */
import { createInterface } from 'node:readline'

const expectedKey = process.env.FAKE_ACP_EXPECT_MODEL_API_KEY
if (expectedKey !== undefined && process.env.MODEL_API_KEY !== expectedKey) {
    throw new Error('Fixture did not receive the expected model key at launch')
}

const expectedTokenStream = process.env.FAKE_ACP_EXPECT_TOKEN_STREAM
if (expectedTokenStream !== undefined && process.env.DSH_ACP_TOKEN_STREAM !== expectedTokenStream) {
    throw new Error('Fixture did not receive the expected ACP token stream setting at launch')
}

const lines = createInterface({ input: process.stdin })
let sessionId = 'fake-session'
let attempt = 0
const pending = new Map()
const permissionReplies = new Map()
let workspace = process.cwd()

function send(message) {
    process.stdout.write(`${JSON.stringify(message)}\n`)
}

function update(update) {
    send({
        jsonrpc: '2.0',
        method: 'session/update',
        params: { sessionId, update },
    })
}

lines.on('line', (line) => {
    let message
    try {
        message = JSON.parse(line)
    } catch {
        return
    }
    if (message.method === 'session/cancel') {
        pending.get(message.params.sessionId)?.({ stopReason: 'cancelled' })
        pending.delete(message.params.sessionId)
        return
    }
    if (message.method === undefined) {
        permissionReplies.get(message.id)?.(message.result)
        permissionReplies.delete(message.id)
        return
    }
    if (message.id === undefined) return
    const reply = (result) =>
        send({ jsonrpc: '2.0', id: message.id, result })

    if (message.method === 'initialize') {
        reply({
            protocolVersion: 1,
            agentCapabilities: {},
            agentInfo: { name: 'fake-acp', version: '1.0.0' },
        })
        return
    }
    if (message.method === 'session/new') {
        sessionId = `fake-${++attempt}`
        workspace = message.params?.cwd ?? workspace
        reply({ sessionId, configOptions: [] })
        return
    }
    if (message.method === 'session/list') {
        reply({
            // dsh-acp lists persisted sessions as { sessionId, cwd } only.
            sessions: [{ sessionId, cwd: workspace }],
            nextCursor: null,
        })
        return
    }
    if (message.method === 'session/resume') {
        const id = message.params?.sessionId
        // Mirrors dsh-acp: the response carries config options only, never the id.
        const rejectWith = (text) =>
            send({ jsonrpc: '2.0', id: message.id, error: { code: -32602, message: text } })
        if (typeof id !== 'string' || id === '') return rejectWith('sessionId is required')
        if (id.startsWith('missing-')) return rejectWith(`session is not resumable: ${id}`)
        if (id.startsWith('busy-')) return rejectWith(`session is already active: ${id}`)
        if (id.startsWith('wrong-cwd-')) {
            return rejectWith(`session cwd does not match: ${message.params?.cwd}`)
        }
        sessionId = id
        workspace = message.params?.cwd ?? workspace
        reply({ configOptions: [] })
        return
    }
    if (message.method === 'session/prompt') {
        sessionId = message.params.sessionId
        if (message.params.prompt[0]?.text === 'permission') {
            const id = 'permission-' + message.id
            pending.set(sessionId, reply)
            permissionReplies.set(id, result => {
                if (!pending.delete(message.params.sessionId)) return
                update({ sessionUpdate: 'agent_message_chunk', content: {
                    type: 'text', text: result?.outcome?.optionId ?? result?.outcome?.outcome ?? 'missing',
                } })
                reply({ stopReason: 'end_turn' })
            })
            send({ jsonrpc: '2.0', id, method: 'session/request_permission', params: {
                sessionId, toolCall: { toolCallId: 'call-approval' },
                options: [
                    { optionId: 'allow-once', kind: 'allow_once', name: 'Allow once' },
                    { optionId: 'reject-once', kind: 'reject_once', name: 'Reject' },
                ],
            } })
            return
        }
        if (message.params.prompt[0]?.text === 'hang') {
            pending.set(sessionId, reply)
            return
        }
        if (message.params.prompt[0]?.text === 'fail-prompt') {
            send({ jsonrpc: '2.0', id: message.id, error: { code: -32603, message: 'fixture prompt failed' } })
            return
        }
        if (message.params.prompt[0]?.text === 'malformed-stdout') {
            process.stdout.write('fixture-private-output\nnull\n[]\ntrue\n')
        }
        if (message.params.prompt[0]?.text === 'ignore-cancel') return
        if (message.params.prompt[0]?.text === 'flood') {
            for (let i = 0; i < 1200; i++) update({ sessionUpdate: 'usage_update', used: i, size: 2000 })
        }
        if (message.params.prompt[0]?.text === 'retry-preview') {
            for (const text of ['Discard me', '']) {
                update({ sessionUpdate: 'agent_message_chunk', messageId: 'token-failed',
                    content: { type: 'text', text }, _meta: { 'dsh-acp/token': true, attemptId: 'failed',
                        ...(text === '' ? { 'dsh-acp/attempt-reset': 'retry' } : {}) } })
            }
        }
        const text = message.params.prompt[0]?.text === 'long-correction' ? 'Answer ' + '界😀'.repeat(1500) : 'Hello'
        update({
            sessionUpdate: 'agent_message_chunk',
            messageId: 'token-a1',
            content: { type: 'text', text: 'Hel' },
            _meta: { 'dsh-acp/token': true, attemptId: 'a1', revision: 1 },
        })
        update({
            sessionUpdate: 'agent_message_chunk',
            messageId: 'token-a1',
            content: { type: 'text', text: 'lo' },
            _meta: { 'dsh-acp/token': true, attemptId: 'a1', revision: 2 },
        })
        update({
            sessionUpdate: 'agent_message_chunk',
            messageId: 'committed-a1',
            content: { type: 'text', text },
        })
        update({
            sessionUpdate: 'tool_call',
            toolCallId: 'call-1',
            title: 'echo',
            name: 'echo',
            kind: 'other',
            status: 'pending',
            rawInput: { text },
        })
        update({
            sessionUpdate: 'tool_call_update',
            toolCallId: 'call-1',
            status: 'completed',
            rawOutput: { ok: true },
        })
        reply({ stopReason: 'end_turn' })
        return
    }
    if (message.method === 'session/close') {
        reply({})
        return
    }
    if (message.method === 'session/set_config_option') {
        reply({ configOptions: [] })
        return
    }
    reply({})
})
