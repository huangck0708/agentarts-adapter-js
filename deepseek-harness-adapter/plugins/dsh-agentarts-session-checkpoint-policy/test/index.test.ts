import { describe, expect, it, vi } from 'vitest'
import { Context } from '@deepseek-ai/cordis'
import { brandString } from '@deepseek-ai/dsh-brand'
import type { Session, SessionId, SessionLogOffset as SessionLogOffsetType } from '@deepseek-ai/dsh-session'
import { SessionLogOffset, SessionSeq } from '@deepseek-ai/dsh-session'
import { TOOL_ABORTED_BEFORE_DISPATCH, type ToolExecutionResult } from '@deepseek-ai/dsh-tools'
import * as CloudCheckpointPolicy from '../src/index.js'

function fakeSession(id: string, seq = 0): Session & { seq: SessionLogOffsetType } {
  const stub = { id: brandString<SessionId>(id), seq: SessionLogOffset(seq) }
  return stub as never
}

describe('@agentarts/dsh-agentarts-session-checkpoint-policy', () => {
  it('skips clean redundant flushes while flushing whenever new events arrive', async () => {
    const ctx = new Context()
    const session = fakeSession('s-1', 1)
    const flush = vi.fn(async () => {})
    ctx.provide('llm', {} as never)
    ctx.provide('sessionPersistence', {} as never)
    ctx.provide('tools', {} as never)
    ctx.provide('sessions', { get: () => session, flush } as never)

    await ctx.plugin(CloudCheckpointPolicy, { skipCleanFlush: true })

    const agent = { session } as never
    await ctx.waterfall('agent/pre-step', { agent, messages: [], turn: 1, step: 1, signal: new AbortController().signal, modelSelection: {} as never }, async () => ({ kind: 'enter', messages: [] }))
    expect(flush).toHaveBeenCalledTimes(1)

    // Second pre-step with no appended events skips flush.
    await ctx.waterfall('agent/pre-step', { agent, messages: [], turn: 1, step: 1, signal: new AbortController().signal, modelSelection: {} as never }, async () => ({ kind: 'enter', messages: [] }))
    expect(flush).toHaveBeenCalledTimes(1)

    // Appending a new event marks session dirty -> next flush runs.
    session.seq = SessionLogOffset(2)
    ctx.emit('session/event', session, { type: 'step/start', seq: SessionSeq(1), time: 1, data: { turn: 1, step: 1 } } as never)
    await ctx.waterfall('agent/pre-step', { agent, messages: [], turn: 1, step: 2, signal: new AbortController().signal, modelSelection: {} as never }, async () => ({ kind: 'enter', messages: [] }))
    expect(flush).toHaveBeenCalledTimes(2)

    await ctx.fiber.dispose()
  })

  it('defers pure read-only tools at step-boundary while enforcing fail-closed flush on mutating tools', async () => {
    const ctx = new Context()
    const session = fakeSession('s-2', 3)
    const flush = vi.fn(async () => {})
    ctx.provide('llm', {} as never)
    ctx.provide('sessionPersistence', {} as never)
    ctx.provide('tools', {} as never)
    ctx.provide('sessions', { get: () => session, flush } as never)

    await ctx.plugin(CloudCheckpointPolicy, {
      skipCleanFlush: true,
      readOnlyToolCheckpoint: 'step-boundary',
      readOnlyTools: ['read', 'glob'],
    })

    const next = vi.fn((): Promise<ToolExecutionResult> => Promise.resolve({
      value: 'ok',
      content: [{ type: 'text', text: 'ok' }],
      isError: false,
    }))
    const signal = new AbortController().signal

    // Read-only tool skips per-call fsync.
    await ctx.waterfall('tools/execute', { name: 'read', agent: { session }, signal } as never, next)
    expect(flush).toHaveBeenCalledTimes(0)
    expect(next).toHaveBeenCalledTimes(1)

    // Side-effecting bash tool strictly flushes before dispatch.
    await ctx.waterfall('tools/execute', { name: 'bash', agent: { session }, signal } as never, next)
    expect(flush).toHaveBeenCalledTimes(1)
    expect(next).toHaveBeenCalledTimes(2)

    // Aborted read-only call still fails closed without dispatching.
    const aborted = new AbortController()
    aborted.abort()
    const res = await ctx.waterfall(
      'tools/execute',
      { name: 'read', agent: { session }, signal: aborted.signal } as never,
      next,
    )
    expect(res.isError).toBe(true)
    expect(res.error?.info?.code).toBe(TOOL_ABORTED_BEFORE_DISPATCH)
    expect(next).toHaveBeenCalledTimes(2)

    await ctx.fiber.dispose()
  })
})
