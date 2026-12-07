import { randomUUID } from 'node:crypto'
import { EventType, createAguiAgent } from '@huaweicloud/agentarts-protocol-agui'
import type { AgentArtsRuntimeApp } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { ExecuteProtocolTurn, ProtocolContext } from '@agentarts/harness-dsh-shared'

type AguiOptions = Parameters<typeof createAguiAgent>[0]
type ProtocolOptions = Pick<AguiOptions, 'authenticate' | 'storage' | 'allowedOrigins'> & { executeTurn: ExecuteProtocolTurn }
interface AgentArtsHost {
    app: AgentArtsRuntimeApp
    protocolOptions(): ProtocolOptions
}

export const name = 'dsh-agentarts-agui'
export const inject = ['agentArtsHost']

export function apply(ctx: ProtocolContext<AgentArtsHost>, config: { maxRequests?: number } = {}) {
    const host = ctx.get('agentArtsHost')
    ctx.effect(() => {
        const registration = host.app.registerProtocol(createAguiProtocol(host.protocolOptions(), config.maxRequests ?? 64))
        return () => registration.dispose()
    }, 'agentarts.agui')
}

export function createAguiProtocol({ executeTurn, ...options }: ProtocolOptions, maxRequests?: number) {
    return createAguiAgent({ ...options, maxRequests, async execute(input, ctx) {
        const last = input.messages.at(-1)
        if (last?.role !== 'user') throw new Error('Expected a user message at the end of the turn')
        const content = last.content
        const prompt = typeof content === 'string' ? content : (content ?? []).map(part => {
            if (part.type !== 'text') throw new Error('Only text input is supported')
            return part.text
        }).join('\n')
        // Emit server-side tool activity with the harness call ID. These tools already ran on the server.
        const history = [...input.messages]
        const textId = randomUUID()
        let text = ''
        let opened = false
        let corrected = false
        const result = await executeTurn(ctx.principal, input.threadId, prompt, ctx.signal, e => {
            if (e.type === 'text_delta' && e.channel === 'message') {
                if (!opened) {
                    ctx.emit({ type: EventType.TEXT_MESSAGE_START, role: 'assistant', messageId: textId })
                    opened = true
                }
                const delta = String(e.delta)
                text += delta
                ctx.emit({ type: EventType.TEXT_MESSAGE_CONTENT, messageId: textId, delta })
            } else if (e.type === 'text_correction' && e.channel === 'message') {
                corrected = true
            } else if (e.type === 'tool_call') {
                const id = String(e.toolCallId), name = String(e.name ?? e.title ?? 'tool')
                const args = JSON.stringify(e.rawInput ?? {})
                ctx.emit({ type: EventType.TOOL_CALL_START, toolCallId: id, toolCallName: name })
                ctx.emit({ type: EventType.TOOL_CALL_ARGS, toolCallId: id, delta: args })
                ctx.emit({ type: EventType.TOOL_CALL_END, toolCallId: id })
                history.push({ role: 'assistant', id: randomUUID(), toolCalls: [{ id, type: 'function', function: { name, arguments: args } }] })
            } else if (e.type === 'tool_call_update' && ['completed', 'failed'].includes(String(e.status))) {
                const id = String(e.toolCallId), messageId = randomUUID()
                const content = JSON.stringify(e.rawOutput ?? e.content ?? e.status)
                ctx.emit({ type: EventType.TOOL_CALL_RESULT, messageId, toolCallId: id, content })
                history.push({ role: 'tool', id: messageId, toolCallId: id, content })
            }
        })
        if (opened) ctx.emit({ type: EventType.TEXT_MESSAGE_END, messageId: textId })
        if (ctx.signal.aborted) return { outcome: { type: 'cancelled' } }
        if (!opened && result.output) ctx.emitText(result.output)
        else if (corrected || text !== result.output) {
            history.push({ role: 'assistant', id: textId, content: result.output })
            ctx.emit({ type: EventType.MESSAGES_SNAPSHOT, messages: history })
        }
        return { result: { stopReason: result.stopReason } }
    } })
}
