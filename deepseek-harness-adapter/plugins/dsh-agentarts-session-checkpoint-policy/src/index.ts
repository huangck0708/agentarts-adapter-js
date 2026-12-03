/**
 * Dirty-sequence gated and side-effect tiered session durability checkpoint
 * policy. Drop-in replacement for `id: session-checkpoint-policy`.
 *
 * Keeps fail-closed durability before every model request and every
 * side-effecting top-level tool dispatch, while optionally skipping no-op
 * flushes when no new session events have been appended and deferring
 * pure read-only tool checkpoints to the step boundary so parallel read waves
 * are not serialized into N independent fsync calls and Zstd frames.
 *
 * @module @agentarts/dsh-agentarts-session-checkpoint-policy
 */

import type { Context } from '@deepseek-ai/cordis'
import z from '@deepseek-ai/schemastery'
import type { PreStepDecision } from '@deepseek-ai/dsh-agent'
import type { StreamChunk } from '@deepseek-ai/dsh-llm'
import type { Session } from '@deepseek-ai/dsh-session'
import type {} from '@deepseek-ai/dsh-session-persistence'
import { TOOL_ABORTED_BEFORE_DISPATCH, type ToolExecutionResult } from '@deepseek-ai/dsh-tools'

/** Cordis plugin name used by Loader diagnostics. */
export const name = 'dsh-agentarts-session-checkpoint-policy'

/** Services whose request, tool, session, and persistence boundaries this policy joins. */
export const inject = ['llm', 'sessionPersistence', 'sessions', 'tools']

/** Checkpoint granularity for configured pure read-only tools. */
export type ReadOnlyToolCheckpointMode = 'every-call' | 'step-boundary'

/** Validated deployment configuration for {@link apply}. */
export interface Config {
  /** Skip `ctx.sessions.flush()` when no events were appended after the last completed flush. */
  skipCleanFlush?: boolean
  /** Whether pure read-only tools flush before every call or at the next step/model/mutating boundary. */
  readOnlyToolCheckpoint?: ReadOnlyToolCheckpointMode
  /** Tool names classified as pure read-only (no external side effects). */
  readOnlyTools?: string[]
}

/** Loader schema validating all checkpoint policy tunables. */
export const Config: z<Config> = z.object({
  skipCleanFlush: z.boolean().default(true),
  readOnlyToolCheckpoint: z.union([z.const('every-call'), z.const('step-boundary')]).default('step-boundary'),
  readOnlyTools: z.array(z.string().min(1)).default(['read', 'glob', 'grep', 'read_image']),
})

/** Resolved immutable runtime policy. */
interface ResolvedConfig {
  readonly skipCleanFlush: boolean
  readonly readOnlyToolCheckpoint: ReadOnlyToolCheckpointMode
  readonly readOnlyTools: ReadonlySet<string>
}

/** Per-session dirty sequence watermark tracked in memory. */
interface SessionFlushState {
  lastAppendedSeq: number
  lastFlushedSeq: number
  /** Whether this session has ever been flushed (guards empty-session materialization). */
  flushedOnce: boolean
}

/** Validate and normalize plugin configuration. */
function resolveConfig(config: Config): ResolvedConfig {
  const mode = config.readOnlyToolCheckpoint ?? 'step-boundary'
  return {
    skipCleanFlush: config.skipCleanFlush ?? true,
    readOnlyToolCheckpoint: mode,
    readOnlyTools: new Set(config.readOnlyTools ?? ['read', 'glob', 'grep', 'read_image']),
  }
}

/** Materialize the canonical result for a call cancelled before tool dispatch. */
function abortedBeforeDispatchResult(): ToolExecutionResult {
  return {
    content: [{ type: 'text', text: 'Error: tool call aborted before dispatch' }],
    isError: true,
    error: {
      message: 'tool call aborted before dispatch',
      info: { name: 'AbortError', code: TOOL_ABORTED_BEFORE_DISPATCH },
    },
  }
}

/**
 * Install dirty-gated and side-effect tiered durability checkpoints.
 * @param ctx - plugin context that owns the listeners.
 * @param config - validated checkpoint policy configuration.
 */
export function apply(ctx: Context, config: Config = {}): void {
  const resolved = resolveConfig(config)
  const states = new WeakMap<Session, SessionFlushState>()

  const stateOf = (session: Session): SessionFlushState => {
    let state = states.get(session)
    if (state === undefined) {
      // Treat already-present events (e.g. appended before plugin mount) as dirty.
      state = { lastAppendedSeq: session.seq, lastFlushedSeq: 0, flushedOnce: false }
      states.set(session, state)
    }
    return state
  }

  const flushIfNeeded = async (session: Session): Promise<void> => {
    const state = stateOf(session)
    const targetSeq = Math.max(state.lastAppendedSeq, session.seq)
    if (resolved.skipCleanFlush && state.flushedOnce && targetSeq <= state.lastFlushedSeq) {
      return
    }
    await ctx.sessions.flush(session)
    state.flushedOnce = true
    if (targetSeq > state.lastFlushedSeq) {
      state.lastFlushedSeq = targetSeq
    }
  }

  const afterCheckpoint = (
    session: Session,
    next: () => AsyncIterable<StreamChunk>,
  ): AsyncIterable<StreamChunk> => {
    return (async function* (): AsyncIterable<StreamChunk> {
      await flushIfNeeded(session)
      yield* next()
    })()
  }

  ctx.effect(() => {
    const offEvent = ctx.on('session/event', (session, event) => {
      const state = stateOf(session)
      const nextSeq = Number(event.seq) + 1
      if (nextSeq > state.lastAppendedSeq) state.lastAppendedSeq = nextSeq
    }, { global: true })

    const offStream = ctx.on('llm/stream', (options, next): AsyncIterable<StreamChunk> => {
      if (options.sessionId === undefined) return next()
      const session = ctx.sessions.get(options.sessionId)
      return session === undefined ? next() : afterCheckpoint(session, next)
    })

    const offTool = ctx.on('tools/execute', async (exec, next): Promise<ToolExecutionResult> => {
      if (exec.agent === undefined || exec.parent !== undefined) return next()
      if (resolved.readOnlyToolCheckpoint === 'step-boundary' && resolved.readOnlyTools.has(exec.name)) {
        if (exec.signal.aborted) return abortedBeforeDispatchResult()
        return next()
      }
      await flushIfNeeded(exec.agent.session)
      if (exec.signal.aborted) return abortedBeforeDispatchResult()
      return next()
    })

    const offPreStep = ctx.on('agent/pre-step', async ({ agent }, next): Promise<PreStepDecision> => {
      await flushIfNeeded(agent.session)
      return next()
    })

    return () => {
      offEvent()
      offStream()
      offTool()
      offPreStep()
    }
  }, 'dsh-agentarts-session-checkpoint-policy.listeners')
}
