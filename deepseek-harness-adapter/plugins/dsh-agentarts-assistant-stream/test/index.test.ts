import { describe, expect, it, vi } from 'vitest'
import { Context } from '@deepseek-ai/cordis'
import { brandString } from '@deepseek-ai/dsh-brand'
import type { Agent, AssistantStreamFrame } from '@deepseek-ai/dsh-agent'
import type { LlmAttemptId } from '@deepseek-ai/dsh-llm'
import { SessionSeq, type SessionId } from '@deepseek-ai/dsh-session'
import * as CloudStreamEmitter from '../src/index.js'

function fakeAgent(id: string): Agent {
  const sessionId = brandString<SessionId>(id)
  const stub = { id: sessionId, session: { id: sessionId } }
  return stub as never
}

describe('@agentarts/dsh-agentarts-assistant-stream', () => {
  it('flushes the first non-empty text delta immediately and coalesces subsequent chunks', async () => {
    vi.useFakeTimers()
    try {
      const ctx = new Context()
      ctx.provide('agents', {} as never)
      const lines: Record<string, unknown>[] = []
      await ctx.plugin(CloudStreamEmitter, {
        enabled: true,
        transport: 'headless',
        coalesceMs: 50,
        writer: { write: line => lines.push(JSON.parse(line) as Record<string, unknown>) },
      })

      const agent = fakeAgent('session-1')
      const attemptId = brandString<LlmAttemptId>('attempt-1')
      const emit = (frame: AssistantStreamFrame) => { ctx.emit('agent/assistant-stream', { agent, frame }) }

      emit({ type: 'start', attemptId, revision: 1, turn: 1, step: 1 })
      emit({ type: 'chunk', attemptId, revision: 2, index: 0, time: 100, chunk: { type: 'text-delta', index: 0, text: 'Hello' } })

      // First visible text delta flushes synchronously without waiting for coalesceMs.
      expect(lines).toEqual([
        { type: 'text_delta', sessionId: 'session-1', attemptId: 'attempt-1', turn: 1, step: 1, revision: 2, index: 0, text: 'Hello' },
      ])

      emit({ type: 'chunk', attemptId, revision: 3, index: 1, time: 105, chunk: { type: 'text-delta', index: 0, text: ', ' } })
      emit({ type: 'chunk', attemptId, revision: 4, index: 2, time: 110, chunk: { type: 'text-delta', index: 0, text: 'world!' } })
      expect(lines).toHaveLength(1)

      vi.advanceTimersByTime(50)
      expect(lines).toHaveLength(2)
      expect(lines[1]?.text).toBe(', world!')

      emit({ type: 'end', attemptId, revision: 5, index: 3, outcome: { kind: 'committed', eventType: 'assistant/message', seq: SessionSeq(10) } })
      expect(lines).toHaveLength(2)

      await ctx.fiber.dispose()
    } finally {
      vi.useRealTimers()
    }
  })

  it('emits attempt_reset when a retried or abandoned attempt already published deltas', async () => {
    const ctx = new Context()
    ctx.provide('agents', {} as never)
    const lines: Record<string, unknown>[] = []
    await ctx.plugin(CloudStreamEmitter, {
      enabled: true,
      transport: 'headless',
      coalesceMs: 0,
      writer: { write: line => lines.push(JSON.parse(line) as Record<string, unknown>) },
    })

    const agent = fakeAgent('session-2')
    const attemptId = brandString<LlmAttemptId>('attempt-fail')
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'start', attemptId, revision: 1, turn: 1, step: 1 } })
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'chunk', attemptId, revision: 2, index: 0, time: 10, chunk: { type: 'text-delta', index: 0, text: 'Partial' } } })
    ctx.emit('agent/assistant-stream', {
      agent,
      frame: {
        type: 'end',
        attemptId,
        revision: 3,
        index: 1,
        outcome: { kind: 'committed', eventType: 'assistant/attempt', seq: SessionSeq(5) },
      },
    })

    expect(lines).toEqual([
      { type: 'text_delta', sessionId: 'session-2', attemptId: 'attempt-fail', turn: 1, step: 1, revision: 2, index: 0, text: 'Partial' },
      { type: 'attempt_reset', sessionId: 'session-2', attemptId: 'attempt-fail', turn: 1, step: 1, revision: 3, index: 1, reason: 'retry' },
    ])

    await ctx.fiber.dispose()
  })

  it('keeps deltas and resets inside ACP session/update notifications', async () => {
    const ctx = new Context()
    ctx.provide('agents', {} as never)
    const lines: unknown[] = []
    await ctx.plugin(CloudStreamEmitter, { transport: 'acp', writer: { write: line => lines.push(JSON.parse(line)) } })
    const agent = fakeAgent('acp-1')
    const attemptId = brandString<LlmAttemptId>('attempt-acp')
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'start', attemptId, revision: 1, turn: 1, step: 1 } })
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'chunk', attemptId, revision: 2, index: 0, time: 1, chunk: { type: 'text-delta', index: 0, text: 'Preview' } } })
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'end', attemptId, revision: 3, index: 1, outcome: { kind: 'committed', eventType: 'assistant/attempt', seq: SessionSeq(5) } } })
    expect(lines).toMatchObject([
      { jsonrpc: '2.0', method: 'session/update', params: { sessionId: 'acp-1', update: {
        sessionUpdate: 'agent_message_chunk', content: { text: 'Preview' }, _meta: { 'dsh-acp/token': true, attemptId, revision: 2 },
      } } },
      { jsonrpc: '2.0', method: 'session/update', params: { sessionId: 'acp-1', update: {
        sessionUpdate: 'agent_message_chunk', content: { text: '' }, _meta: { 'dsh-acp/token': true, 'dsh-acp/attempt-reset': 'retry', attemptId },
      } } },
    ])
    await ctx.fiber.dispose()
  })

  it('rejects sink=file without filePath and respects enabled=false', async () => {
    const ctx = new Context()
    ctx.provide('agents', {} as never)
    await expect(ctx.plugin(CloudStreamEmitter, { sink: 'file', transport: 'headless' })).rejects.toThrow(/filePath/)
    const lines: string[] = []
    await ctx.plugin(CloudStreamEmitter, { enabled: false, writer: { write: line => lines.push(line) } })
    const agent = fakeAgent('session-3')
    const attemptId = brandString<LlmAttemptId>('attempt-off')
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'start', attemptId, revision: 1, turn: 1, step: 1 } })
    ctx.emit('agent/assistant-stream', { agent, frame: { type: 'chunk', attemptId, revision: 2, index: 0, time: 1, chunk: { type: 'text-delta', index: 0, text: 'Ignored' } } })
    expect(lines).toEqual([])
    await ctx.fiber.dispose()
  })
})
