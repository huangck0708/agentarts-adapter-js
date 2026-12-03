/**
 * Real-time assistant previews over ACP JSON-RPC or Headless NDJSON.
 *
 * Publishes non-durable `text_delta` (and optional `reasoning_delta`) frames as
 * soon as model chunks arrive, flushing the first non-empty text chunk of each
 * attempt immediately to minimize user-visible TTFT while coalescing subsequent
 * chunks. Emits `attempt_reset` whenever an attempt that already published
 * deltas fails, retries, or is abandoned so downstream clients stay consistent
 * with durable `assistant/message` commits.
 *
 * @module @agentarts/dsh-agentarts-assistant-stream
 */

import { appendFileSync } from 'node:fs'
import type { Context } from '@deepseek-ai/cordis'
import z from '@deepseek-ai/schemastery'
import type { Agent, AssistantStreamFrame } from '@deepseek-ai/dsh-agent'
import type { LlmAttemptId } from '@deepseek-ai/dsh-llm'
import { assertNever } from '@deepseek-ai/dsh-util-values'

/** Cordis plugin name used by Loader diagnostics. */
export const name = 'dsh-agentarts-assistant-stream'

/** Core service required so live agent stream events are available. */
export const inject = ['agents']

/** Output destination supported by the emitter. */
export type StreamEmitterSink = 'stdout' | 'stderr' | 'file'

/** Minimal synchronous line sink used by runtime writers and tests. */
export interface StreamLineWriter {
  /** Write one complete newline-terminated NDJSON record. */
  write(chunk: string): unknown
}

/** Validated deployment configuration for {@link apply}. */
export interface Config {
  /** Enable or disable live delta emission without unmounting the plugin. */
  enabled?: boolean
  /** Output format selected by the running profile. */
  transport?: 'acp' | 'headless'
  /** Destination stream: `stdout` (compatible with headless `--json`), `stderr`, or `file` (out-of-band for SDK stdio). */
  sink?: StreamEmitterSink
  /** File path appended with NDJSON delta frames when `sink` is `file`. */
  filePath?: string
  /** Emit `reasoning_delta` frames alongside `text_delta`. */
  emitReasoning?: boolean
  /** Coalescing window in milliseconds for non-initial deltas; `0` flushes every delta immediately. */
  coalesceMs?: number
  /** Flush pending buffered bytes once a single delta frame reaches this byte threshold. */
  maxPendingBytes?: number
  /** Optional runtime sink override for programmatic tests. */
  writer?: StreamLineWriter
}

/** Loader schema validating all deployment tunables. */
export const Config: z<Config> = z.object({
  enabled: z.boolean().default(true),
  transport: z.union([z.const('acp'), z.const('headless')]),
  sink: z.union([z.const('stdout'), z.const('stderr'), z.const('file')]).default('stdout'),
  filePath: z.string(),
  emitReasoning: z.boolean().default(false),
  coalesceMs: z.number().step(1).min(0).max(500).default(16),
  maxPendingBytes: z.number().step(1).min(256).max(262_144).default(8192),
})

/** Resolved immutable runtime configuration. */
interface ResolvedConfig {
  readonly enabled: boolean
  readonly transport: 'acp' | 'headless'
  readonly emitReasoning: boolean
  readonly coalesceMs: number
  readonly maxPendingBytes: number
  readonly writer: StreamLineWriter
}

/** Per-attempt ephemeral coalescing state held in memory while an attempt streams. */
interface AttemptStreamState {
  readonly sessionId: string
  readonly attemptId: LlmAttemptId
  readonly turn: number
  readonly step: number
  pendingKind: 'text' | 'reasoning' | undefined
  pendingText: string
  pendingBytes: number
  revision: number
  index: number
  firstTextSent: boolean
  emittedAnyDelta: boolean
  timer: ReturnType<typeof setTimeout> | undefined
}

/** Validate and normalize plugin config into an immutable runtime policy. */
function resolveConfig(config: Config): ResolvedConfig {
  const enabled = config.enabled ?? true
  if (enabled && config.transport === undefined) {
    throw new Error('dsh-agentarts-assistant-stream: select the acp or headless transport')
  }
  const transport = config.transport ?? 'headless'
  const sink = config.sink ?? 'stdout'
  const filePath = config.filePath
  if (enabled && sink === 'file' && (filePath === undefined || filePath.trim() === '')) {
    throw new Error('dsh-agentarts-assistant-stream: filePath is required when sink is "file"')
  }
  const coalesceMs = config.coalesceMs ?? 16
  if (!Number.isInteger(coalesceMs) || coalesceMs < 0 || coalesceMs > 500) {
    throw new Error(`dsh-agentarts-assistant-stream: coalesceMs must be an integer in [0, 500], got ${String(coalesceMs)}`)
  }
  const maxPendingBytes = config.maxPendingBytes ?? 8192
  if (!Number.isInteger(maxPendingBytes) || maxPendingBytes < 256 || maxPendingBytes > 262_144) {
    throw new Error(`dsh-agentarts-assistant-stream: maxPendingBytes must be an integer in [256, 262144], got ${String(maxPendingBytes)}`)
  }
  const writer: StreamLineWriter = config.writer ?? (
    sink === 'stdout'
      ? process.stdout
      : sink === 'stderr'
        ? process.stderr
        : {
          write(chunk: string): void {
            appendFileSync(filePath as string, chunk, 'utf8')
          },
        }
  )
  return {
    enabled,
    transport,
    emitReasoning: config.emitReasoning ?? false,
    coalesceMs,
    maxPendingBytes,
    writer,
  }
}

/**
 * Subscribe to `agent/assistant-stream` and emit real-time NDJSON delta frames
 * with immediate first-token flush and retry/abandonment reset notifications.
 * @param ctx - plugin context owning the listener and timers.
 * @param config - validated emitter configuration.
 */
export function apply(ctx: Context, config: Config = {}): void {
  const resolved = resolveConfig(config)
  if (!resolved.enabled) return

  const states = new Map<Agent, AttemptStreamState>()
  let outputFailed = false

  const emitLine = (payload: Record<string, unknown>): void => {
    if (outputFailed) return
    try {
      resolved.writer.write(`${JSON.stringify(payload)}\n`)
    } catch (error) {
      outputFailed = true
      ctx.logger.warn('dsh-agentarts-assistant-stream: preview output failed: %s', String(error))
    }
  }

  const emitPreview = (
    state: AttemptStreamState,
    type: 'text_delta' | 'reasoning_delta' | 'attempt_reset',
    text: string,
    reason?: 'retry' | 'abandoned',
  ): void => {
    const { sessionId, attemptId, turn, step, revision, index } = state
    if (resolved.transport === 'headless') {
      emitLine({ type, sessionId, attemptId, turn, step, revision, index, ...(reason ? { reason } : { text }) })
      return
    }
    emitLine({
      jsonrpc: '2.0',
      method: 'session/update',
      params: {
        sessionId,
        update: {
          sessionUpdate: type === 'reasoning_delta' ? 'agent_thought_chunk' : 'agent_message_chunk',
          messageId: `token-${attemptId}`,
          content: { type: 'text', text },
          _meta: { 'dsh-acp/token': true, attemptId, revision, index, ...(reason ? { 'dsh-acp/attempt-reset': reason } : {}) },
        },
      },
    })
  }

  const clearTimer = (state: AttemptStreamState): void => {
    if (state.timer !== undefined) {
      clearTimeout(state.timer)
      state.timer = undefined
    }
  }

  const flushPending = (state: AttemptStreamState): void => {
    clearTimer(state)
    if (state.pendingKind === undefined || state.pendingText === '') return
    const type = state.pendingKind === 'text' ? 'text_delta' : 'reasoning_delta'
    const text = state.pendingText
    state.pendingKind = undefined
    state.pendingText = ''
    state.pendingBytes = 0
    state.emittedAnyDelta = true
    emitPreview(state, type, text)
  }

  const enqueueDelta = (state: AttemptStreamState, kind: 'text' | 'reasoning', text: string, revision: number, index: number): void => {
    if (text === '') return
    if (state.pendingKind !== undefined && state.pendingKind !== kind) {
      flushPending(state)
    }
    state.pendingKind = kind
    state.revision = revision
    state.index = index
    state.pendingText += text
    state.pendingBytes += Buffer.byteLength(text, 'utf8')

    // Flush the first non-empty assistant text chunk immediately so coalescing
    // never adds latency to user-visible TTFT.
    const isFirstVisibleText = kind === 'text' && !state.firstTextSent && state.pendingText.trim().length > 0
    if (isFirstVisibleText) {
      state.firstTextSent = true
      flushPending(state)
      return
    }
    if (resolved.coalesceMs === 0 || state.pendingBytes >= resolved.maxPendingBytes) {
      flushPending(state)
      return
    }
    if (state.timer === undefined) {
      state.timer = setTimeout(() => {
        flushPending(state)
      }, resolved.coalesceMs)
      state.timer.unref()
    }
  }

  const onFrame = (agent: Agent, frame: AssistantStreamFrame): void => {
    switch (frame.type) {
      case 'start': {
        const previous = states.get(agent)
        if (previous !== undefined) clearTimer(previous)
        states.set(agent, {
          sessionId: String(agent.session.id),
          attemptId: frame.attemptId,
          turn: frame.turn,
          step: frame.step,
          pendingKind: undefined,
          pendingText: '',
          pendingBytes: 0,
          revision: frame.revision,
          index: 0,
          firstTextSent: false,
          emittedAnyDelta: false,
          timer: undefined,
        })
        return
      }
      case 'chunk': {
        const state = states.get(agent)
        if (state === undefined || state.attemptId !== frame.attemptId) return
        const chunk = frame.chunk
        switch (chunk.type) {
          case 'text-delta':
            enqueueDelta(state, 'text', chunk.text, frame.revision, frame.index)
            return
          case 'reasoning-delta':
            if (resolved.emitReasoning) enqueueDelta(state, 'reasoning', chunk.text, frame.revision, frame.index)
            return
          case 'block-start':
          case 'block-end':
          case 'tool-call-delta':
          case 'usage':
          case 'finish':
            flushPending(state)
            return
          /* v8 ignore next -- closed-union exhaustiveness guard */
          default:
            return assertNever(chunk, 'dsh-agentarts-assistant-stream chunk')
        }
      }
      case 'end': {
        const state = states.get(agent)
        if (state === undefined || state.attemptId !== frame.attemptId) return
        states.delete(agent)
        if (frame.outcome.kind === 'committed' && frame.outcome.eventType === 'assistant/message') {
          flushPending(state)
          return
        }
        clearTimer(state)
        if (state.emittedAnyDelta) {
          state.revision = frame.revision
          state.index = frame.index
          emitPreview(state, 'attempt_reset', '', frame.outcome.kind === 'abandoned' ? 'abandoned' : 'retry')
        }
        return
      }
      /* v8 ignore next -- closed-union exhaustiveness guard */
      default:
        return assertNever(frame, 'dsh-agentarts-assistant-stream frame')
    }
  }

  ctx.effect(() => {
    const offStream = ctx.on('agent/assistant-stream', ({ agent, frame }) => {
      onFrame(agent, frame)
    }, { global: true })
    const offDisposed = ctx.on('agent/disposed', ({ agent }) => {
      const state = states.get(agent)
      if (state === undefined) return
      clearTimer(state)
      states.delete(agent)
    }, { global: true })
    return () => {
      offStream()
      offDisposed()
      for (const state of states.values()) clearTimer(state)
      states.clear()
    }
  }, 'dsh-agentarts-assistant-stream.subscribe')
}
