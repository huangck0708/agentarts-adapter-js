import { JsonResponse, type RequestContext } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { AcpRuntime } from '../../src/runtime.js'
import { RuntimeError, toRuntimeError } from '../../src/errors.js'
import { normalizePayload, project } from '../../src/turn-events.js'
import type { TurnRequest } from '../../src/types.js'

const SESSION_HEADER = 'x-hw-agentarts-session-id'

function asString(value: unknown): string | null {
    return typeof value === 'string' && value !== '' ? value : null
}

function errorResponse(error: unknown, sessionId?: string | null): JsonResponse {
    // 保留 RuntimeError 的状态码（404/409/502/503）；其余按请求错误处理
    const statusCode = error instanceof RuntimeError ? error.statusCode : 400
    return new JsonResponse({
        statusCode,
        headers: sessionId ? { [SESSION_HEADER]: sessionId } : {},
        content: {
            error: {
                code:
                    error !== null && typeof error === 'object' && 'code' in error
                        ? String((error as { code: unknown }).code)
                        : 'invalid_request',
                message: error instanceof Error ? error.message : String(error),
            },
        },
    })
}

/** `/invocations` with SSE token frames, management actions, or JSON when `stream:false`. */
export function createInvocationHandler(runtime: AcpRuntime) {
    return async (
        payload: unknown,
        context?: RequestContext,
    ): Promise<JsonResponse | AsyncIterable<Record<string, unknown>>> => {
        const body = (payload ?? {}) as Record<string, unknown>
        const action = String(body.action ?? 'prompt').toLowerCase()
        if (!['prompt', 'invoke', 'chat', 'run'].includes(action)) {
            return handleAction(runtime, action, body, context)
        }

        let request: TurnRequest & { stream: boolean }
        try {
            request = normalizePayload(payload, context)
        } catch (error) {
            return errorResponse(error, asString(body.sessionId) ?? context?.sessionId)
        }

        let handle
        try {
            handle = await runtime.runTurn(request, context?.signal)
        } catch (error) {
            return errorResponse(toRuntimeError(error), request.sessionId)
        }

        if (!request.stream) {
            const result = await handle.result
            return new JsonResponse({
                statusCode: result.ok ? 200 : result.error?.statusCode ?? 502,
                content: result.ok
                    ? {
                          output: result.output,
                          thought: result.thought,
                          stopReason: result.stopReason,
                          sessionId: result.sessionId,
                          acpSessionId: result.acpSessionId,
                          cwd: result.cwd,
                      }
                    : { error: result.error ?? { code: 'runtime_error', message: 'failed' } },
                headers: { [SESSION_HEADER]: request.sessionId },
            })
        }

        return (async function* () {
            try {
                for await (const event of handle.events) {
                    if (event.type !== 'error' && event.type !== 'run_finished') yield project(event)
                }
                const result = await handle.result
                if (result.ok) {
                    yield project({
                        type: 'run_finished',
                        stopReason: result.stopReason,
                        output: result.output,
                        thought: result.thought,
                    })
                } else {
                    const error = result.error ?? { code: 'runtime_error', message: 'failed' }
                    yield project({ type: 'error', ...error })
                }
            } finally {
                handle.cancel()
                await handle.result
            }
        })()
    }
}

export async function handleAction(
    runtime: AcpRuntime,
    action: string,
    body: Record<string, unknown>,
    context?: RequestContext,
): Promise<JsonResponse> {
    const sessionId = asString(body.sessionId) ?? asString(context?.sessionId)
    try {
        if (action === 'list' || action === 'list_sessions' || action === 'sessions') {
            const result = await runtime.listSessions({
                ...(asString(body.cwd) === null ? {} : { cwd: asString(body.cwd) as string }),
                ...(asString(body.cursor) === null ? {} : { cursor: asString(body.cursor) as string }),
            })
            return new JsonResponse({ content: result })
        }
        if (sessionId === null) {
            return new JsonResponse({
                statusCode: 400,
                content: { error: { code: 'invalid_request', message: 'sessionId is required' } },
            })
        }
        if (action === 'close') {
            const closed = await runtime.closeSession(sessionId)
            return new JsonResponse({
                content: { closed, sessionId },
                headers: { [SESSION_HEADER]: sessionId },
            })
        }
        if (action === 'cancel') {
            const cancelled = runtime.cancelSession(sessionId)
            return new JsonResponse({
                content: { cancelled, sessionId },
                headers: { [SESSION_HEADER]: sessionId },
            })
        }
        if (action === 'set_config' || action === 'config') {
            const configOptions = Array.isArray(body.configOptions)
                ? (body.configOptions as Array<{ configId: string; value: string }>)
                : undefined
            const result = await runtime.setConfig(sessionId, {
                ...(asString(body.model) === null ? {} : { model: asString(body.model) as string }),
                ...(asString(body.reasoningEffort) === null
                    ? {}
                    : { reasoningEffort: asString(body.reasoningEffort) as string }),
                ...(configOptions === undefined ? {} : { configOptions }),
            })
            return new JsonResponse({
                content: result,
                headers: { [SESSION_HEADER]: sessionId },
            })
        }
        return new JsonResponse({
            statusCode: 400,
            headers: { [SESSION_HEADER]: sessionId },
            content: { error: { code: 'invalid_action', message: `unknown action: ${action}` } },
        })
    } catch (error) {
        return errorResponse(toRuntimeError(error), sessionId)
    }
}
