import { randomUUID } from 'node:crypto'
import type { RequestContext } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { RuntimeEvent, TurnRequest } from './types.js'

function asString(value: unknown): string | null {
    return typeof value === 'string' && value !== '' ? value : null
}

export function normalizePayload(payload: unknown, context?: RequestContext): TurnRequest & {
    stream: boolean
} {
    const body = (payload ?? {}) as Record<string, unknown>
    const prompt = asString(body.prompt) ?? asString(body.input) ?? asString(body.message)
    if (prompt === null) {
        throw new Error('prompt is required')
    }
    const sessionId =
        asString(body.sessionId) ?? asString(context?.sessionId) ?? randomUUID()
    // NaN 会被 setTimeout 当作 0 立即触发；非法值必须挡在入队前
    const timeoutMs = body.timeoutMs === undefined ? undefined : Number(body.timeoutMs)
    if (timeoutMs !== undefined && (!Number.isInteger(timeoutMs) || timeoutMs <= 0 || timeoutMs > 2_147_483_647)) {
        throw new Error('timeoutMs must be a positive 32-bit integer')
    }
    return {
        sessionId,
        prompt,
        eventId: asString(body.eventId) ?? undefined,
        attempt: typeof body.attempt === 'number' ? body.attempt : undefined,
        stream: body.stream !== false,
        ...(asString(body.cwd) === null ? {} : { cwd: asString(body.cwd) as string }),
        ...(asString(body.acpSessionId) === null
            ? {}
            : { acpSessionId: asString(body.acpSessionId) as string }),
        ...(body.mcpServers === undefined ? {} : { mcpServers: body.mcpServers as never }),
        ...(body.gateway === undefined ? {} : { gateway: body.gateway as never }),
        ...(asString(body.systemPrompt) === null
            ? {}
            : { systemPrompt: asString(body.systemPrompt) as string }),
        ...(asString(body.systemPromptMode) === null
            ? {}
            : {
                  systemPromptMode: asString(body.systemPromptMode) as
                      | 'append'
                      | 'replace'
                      | 'replace-all',
              }),
        ...(timeoutMs === undefined ? {} : { timeoutMs }),
        ...(body.permission === undefined
            ? {}
            : {
                  permission:
                      typeof body.permission === 'string'
                          ? ({ mode: body.permission } as never)
                          : (body.permission as never),
              }),
    }
}

export function project(event: RuntimeEvent): Record<string, unknown> & { type: string } {
    switch (event.type) {
        case 'session':
            return {
                type: 'session_ready',
                sessionId: event.sessionId,
                acpSessionId: event.acpSessionId,
                cwd: event.cwd,
                reused: event.reused,
                mcpServers: event.mcpServers,
            }
        case 'text_start':
        case 'text_delta':
        case 'text_end':
        case 'text_correction':
            return { ...event }
        case 'tool_call':
        case 'tool_call_update':
            return { ...event }
        case 'usage':
            return { type: 'usage', used: event.used, size: event.size }
        case 'permission_request':
            return {
                type: 'permission_request',
                requestId: event.requestId,
                sessionId: event.sessionId,
                acpSessionId: event.acpSessionId,
                toolCall: event.toolCall,
                options: event.options,
                expiresAt: event.expiresAt,
            }
        case 'permission_resolved':
            return {
                type: 'permission_resolved',
                requestId: event.requestId,
                decision: event.decision,
                optionId: event.optionId,
                source: event.source,
            }
        case 'error':
            return {
                type: 'error',
                code: event.code,
                message: event.message,
                statusCode: event.statusCode,
                data: event.data,
            }
        case 'run_finished':
            return {
                type: 'run_finished',
                stopReason: event.stopReason,
                output: event.output,
                thought: event.thought,
            }
        default:
            return { ...event }
    }
}
