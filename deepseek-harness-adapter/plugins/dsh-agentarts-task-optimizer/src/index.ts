/**
 * Capability-aware tool filtering and prefix-stable execution-efficiency
 * guidance for multi-step cloud workloads.
 *
 * 1. Filter image tools at Agent creation, and update the restriction when a
 *    session explicitly selects a different model route.
 * 2. Registers a static, prefix-stable system-prompt section guiding batch
 *    inspection, intermediate artifact reuse on large datasets, and surgical
 *    edits over repeated full-file rewrites.
 *
 * @module @agentarts/dsh-agentarts-task-optimizer
 */

import type { Context } from '@deepseek-ai/cordis'
import z from '@deepseek-ai/schemastery'
import type { Agent } from '@deepseek-ai/dsh-agent'
import type {} from '@deepseek-ai/dsh-llm'
import type {} from '@deepseek-ai/dsh-system-prompt'
import type {} from '@deepseek-ai/dsh-tools'

/** Cordis plugin name used by Loader diagnostics. */
export const name = 'dsh-agentarts-task-optimizer'

/** Required core services. */
export const inject = ['agents', 'llm', 'systemPrompt', 'tools']

/** Default static execution-efficiency guidance section (prefix-stable, zero interpolation). */
export const DEFAULT_CONVERGENCE_GUIDANCE = [
  'Execution efficiency for multi-step data and document tasks:',
  '- Batch related read-only inspections (directory structure, schemas, library checks, data profiling) into a single structured command instead of issuing many tiny exploratory steps.',
  '- When processing large spreadsheets, archives, or corpora, parse raw source files once and cache normalized intermediate data in a temporary workspace directory so later build and verification steps reuse it instead of repeatedly re-parsing raw inputs.',
  '- Prefer targeted edits over rewriting entire scripts from scratch, and run final artifact checks (formulas, counts, rendering) in one consolidated verification pass before removing temporary files.',
].join('\n')

/** Validated deployment configuration for {@link apply}. */
export interface Config {
  /** Hide configured image-input tools on agents whose model route does not declare image input. */
  hideUnsupportedMediaTools?: boolean
  /** Global tool names requiring image input to restrict on text-only models. */
  mediaToolNames?: string[]
  /** Register the static prefix-stable batching and caching prompt section. */
  enableBatchingGuidance?: boolean
  /** Order slot for the system-prompt section. */
  guidanceOrder?: number
}

/** Loader schema for all plugin tunables. */
export const Config: z<Config> = z.object({
  hideUnsupportedMediaTools: z.boolean().default(true),
  mediaToolNames: z.array(z.string().min(1)).default(['read_image']),
  enableBatchingGuidance: z.boolean().default(false),
  guidanceOrder: z.number().step(1).min(0).max(10_000).default(850),
})

/** Resolved immutable runtime policy. */
interface ResolvedConfig {
  readonly hideUnsupportedMediaTools: boolean
  readonly mediaToolNames: readonly string[]
  readonly enableBatchingGuidance: boolean
  readonly guidanceOrder: number
}

interface AgentRestriction {
  agent: Agent
  route?: { provider: string; model: string }
  release?: () => void
}

/** Validate and normalize plugin configuration. */
function resolveConfig(config: Config): ResolvedConfig {
  const mediaToolNames = config.mediaToolNames ?? ['read_image']
  const guidanceOrder = config.guidanceOrder ?? 850
  if (!Number.isInteger(guidanceOrder) || guidanceOrder < 0 || guidanceOrder > 10_000) {
    throw new Error(`dsh-agentarts-task-optimizer: guidanceOrder must be an integer in [0, 10000], got ${String(guidanceOrder)}`)
  }
  return {
    hideUnsupportedMediaTools: config.hideUnsupportedMediaTools ?? true,
    mediaToolNames: [...new Set(mediaToolNames)],
    enableBatchingGuidance: config.enableBatchingGuidance ?? false,
    guidanceOrder,
  }
}

/** Resolve the agent's initial provider/model pair without starting a step. */
function resolveAgentRoute(agent: Agent): { provider: string; model: string } | undefined {
  const selected = agent.model.current()
  if (selected !== undefined) {
    return { provider: selected.provider, model: selected.model }
  }
  const provider = agent.options.provider
  const model = agent.options.model
  if (typeof provider === 'string' && provider.length > 0 && typeof model === 'string' && model.length > 0) {
    return { provider, model }
  }
  return undefined
}

/**
 * Install creation-time capability tool restriction and optional static
 * execution-efficiency prompt guidance.
 * @param ctx - plugin context owning the listeners and prompt section.
 * @param config - validated plugin configuration.
 */
export function apply(ctx: Context, config: Config = {}): void {
  const resolved = resolveConfig(config)

  if (resolved.enableBatchingGuidance) {
    ctx.effect(() => ctx.systemPrompt.section({
      name: 'dsh-agentarts-task-optimizer/execution-efficiency',
      order: resolved.guidanceOrder,
      text: DEFAULT_CONVERGENCE_GUIDANCE,
      interpolate: false,
    }), 'dsh-agentarts-task-optimizer.guidance')
  }

  if (resolved.hideUnsupportedMediaTools && resolved.mediaToolNames.length > 0) {
    const restrictions = new Map<Agent['session'], AgentRestriction>()

    const refresh = async (state: AgentRestriction, route: { provider: string; model: string }, signal?: AbortSignal): Promise<void> => {
      if (state.route?.provider === route.provider && state.route.model === route.model) return
      state.route = route
      state.release?.()
      delete state.release
      try {
        const info = await ctx.llm.resolveModelInfo(route.provider, route.model, signal)
        if (restrictions.get(state.agent.session) !== state || state.route !== route) return
        if (info.inputModalities?.includes('image')) return
        const deny = resolved.mediaToolNames.filter(toolName => ctx.tools.get(toolName, state.agent) !== undefined)
        if (deny.length > 0) state.release = state.agent.ctx.tools.restrict({ deny })
      } catch (error: unknown) {
        ctx.logger.debug(`dsh-agentarts-task-optimizer: skipped capability check for ${route.provider}/${route.model}: ${String(error)}`)
      }
    }

    ctx.effect(() => {
      const offCreated = ctx.on('agent/created', async ({ agent, signal }) => {
        const state = { agent }
        restrictions.set(agent.session, state)
        const route = resolveAgentRoute(agent)
        if (route) await refresh(state, route, signal)
      }, { global: true })
      const offSelection = ctx.on('session/event', (session, event) => {
        if (event.type !== 'model/selection') return
        const state = restrictions.get(session)
        if (state) void refresh(state, event.data)
      }, { global: true })
      const offDisposed = ctx.on('agent/disposed', ({ agent }) => {
        restrictions.get(agent.session)?.release?.()
        restrictions.delete(agent.session)
      }, { global: true })
      return () => {
        offCreated()
        offSelection()
        offDisposed()
        for (const state of restrictions.values()) state.release?.()
        restrictions.clear()
      }
    }, 'dsh-agentarts-task-optimizer.capability-guard')
  }
}
