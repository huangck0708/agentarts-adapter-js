import { describe, expect, it, vi } from 'vitest'
import { Context } from '@deepseek-ai/cordis'
import { brandString } from '@deepseek-ai/dsh-brand'
import type { Agent } from '@deepseek-ai/dsh-agent'
import type { SessionId } from '@deepseek-ai/dsh-session'
import * as CloudTaskOptimizer from '../src/index.js'

function createFakeAgent(options: { provider: string; model: string }, restrict: ReturnType<typeof vi.fn>): Agent {
  const id = brandString<SessionId>('session-opt-1')
  const stub = {
    id,
    session: { id },
    options,
    model: { current: () => ({ provider: options.provider, model: options.model }) },
    ctx: { tools: { restrict } },
  }
  return stub as never
}

describe('@agentarts/dsh-agentarts-task-optimizer', () => {
  it('restricts read_image at agent/created when the model does not declare image input', async () => {
    const ctx = new Context()
    const sectionDispose = vi.fn()
    const sectionRegister = vi.fn(() => sectionDispose)
    const restrict = vi.fn(() => () => {})

    ctx.provide('agents', {} as never)
    ctx.provide('llm', {
      resolveModelInfo: vi.fn(async () => ({ id: 'text-only', inputModalities: ['text'] })),
    } as never)
    ctx.provide('systemPrompt', { section: sectionRegister } as never)
    ctx.provide('tools', {
      get: vi.fn((name: string) => (name === 'read_image' ? { name } : undefined)),
    } as never)

    await ctx.plugin(CloudTaskOptimizer, {
      hideUnsupportedMediaTools: true,
      enableBatchingGuidance: true,
    })

    expect(sectionRegister).toHaveBeenCalledTimes(1)

    const agent = createFakeAgent({ provider: 'my-blue', model: 'text-only' }, restrict)
    await ctx.serial('agent/created', { agent, source: 'startup' })

    expect(restrict).toHaveBeenCalledTimes(1)
    expect(restrict).toHaveBeenCalledWith({ deny: ['read_image'] })

    await ctx.fiber.dispose()
    expect(sectionDispose).toHaveBeenCalledTimes(1)
  })

  it('keeps read_image visible when the model declares image input', async () => {
    const ctx = new Context()
    const restrict = vi.fn(() => () => {})

    ctx.provide('agents', {} as never)
    ctx.provide('llm', {
      resolveModelInfo: vi.fn(async () => ({ id: 'vision-model', inputModalities: ['text', 'image'] })),
    } as never)
    ctx.provide('systemPrompt', { section: vi.fn(() => () => {}) } as never)
    ctx.provide('tools', {
      get: vi.fn((name: string) => (name === 'read_image' ? { name } : undefined)),
    } as never)

    await ctx.plugin(CloudTaskOptimizer, {
      hideUnsupportedMediaTools: true,
      enableBatchingGuidance: false,
    })

    const agent = createFakeAgent({ provider: 'my-blue', model: 'vision-model' }, restrict)
    await ctx.serial('agent/created', { agent, source: 'startup' })

    expect(restrict).not.toHaveBeenCalled()
    await ctx.fiber.dispose()
  })

  it('lifts the old text-only restriction when ACP selects a vision route', async () => {
    const ctx = new Context()
    const release = vi.fn()
    const restrict = vi.fn(() => release)
    const resolveModelInfo = vi.fn(async (_provider: string, model: string) => ({
      inputModalities: model === 'vision' ? ['text', 'image'] : ['text'],
    }))
    ctx.provide('agents', {} as never)
    ctx.provide('llm', { resolveModelInfo } as never)
    ctx.provide('systemPrompt', {} as never)
    ctx.provide('tools', { get: vi.fn(() => ({ name: 'read_image' })) } as never)
    await ctx.plugin(CloudTaskOptimizer, {})

    const agent = createFakeAgent({ provider: 'custom', model: 'text' }, restrict)
    await ctx.serial('agent/created', { agent, source: 'startup' })
    expect(restrict).toHaveBeenCalledOnce()
    ctx.emit('session/event', agent.session, { type: 'model/selection', data: { provider: 'custom', model: 'vision' } } as never)
    expect(release).toHaveBeenCalledOnce()
    expect(resolveModelInfo).toHaveBeenLastCalledWith('custom', 'vision', undefined)
    await ctx.fiber.dispose()
    expect(restrict).toHaveBeenCalledOnce()
  })
})
