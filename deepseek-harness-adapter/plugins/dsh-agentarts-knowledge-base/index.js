/**
 * dsh-agentarts-knowledge-base — Huawei Cloud AgentArts Knowledge Base for DeepSeek Harness.
 *
 * A Host bundle that registers one `knowledge_query` tool, letting the model
 * search the deployment's knowledge bases by semantic similarity. It carries
 * its own control-plane client (`src/gateway.js`) and imports no
 * `@deepseek-ai/*` package; the credentials and the request signing come from
 * the AgentArts SDK.
 *
 * The knowledge bases and the configuration sources are described in
 * `src/config.js`.
 *
 * @module @agentarts/dsh-agentarts-knowledge-base
 */

import { checkReady, resolveConfig } from './src/config.js'
import { IamAuth } from './src/iam-auth.js'
import { KnowledgeBaseGateway } from './src/gateway.js'
import { applyTools } from './src/tools.js'
import { createLogger } from './src/log.js'

/** Cordis plugin name used by loader diagnostics. */
export const name = 'dsh-agentarts-knowledge-base'

/** The tool registry is the one service this plugin cannot work without. */
export const inject = ['tools']

/**
 * System-prompt section order for the tool guidance, below the repository's
 * own tool sections, which start at 1000.
 */
const PROMPT_ORDER = 107

/**
 * Tool guidance appended to the system prompt.
 *
 * @returns {string} the guidance text
 */
function toolPrompt() {
  return [
    'knowledge_query searches the Huawei Cloud AgentArts knowledge bases by semantic similarity;',
    'it returns relevant document chunks with titles, scores, categories and tags.',
    'Use it when you need to look up product documentation, technical specifications,',
    'FAQs, internal knowledge or operational guides.',
    'Search the knowledge base before answering domain-specific questions to ground your response.',
  ].join(' ')
}

/**
 * Register the plugin.
 *
 * @param {object} ctx - Cordis plugin context
 * @param {object} [rawConfig] - the row's `config` from the bundle patch
 */
export function apply(ctx, rawConfig) {
  const log = createLogger(ctx, name)
  const config = resolveConfig(rawConfig, process.env)
  // Request signing: each request takes fresh credentials from the AgentArts
  // SDK credential chain.
  const auth = new IamAuth({ log })
  // The master switch: when off, nothing is registered.
  if (!config.enabled) return

  const readiness = checkReady(config)
  if (!readiness.ok) {
    // Unconfigured is a normal state: stay mounted and register nothing.
    log.info(`inactive — ${readiness.reason}`)
    return
  }

  // One gateway per knowledge base; the tool dispatches on the id the model names.
  const gateways = new Map()
  for (const knowledgeBase of config.knowledgeBases) {
    // Each request owns its AbortSignal, so the gateway holds nothing to dispose.
    gateways.set(knowledgeBase.id, new KnowledgeBaseGateway(config, knowledgeBase, auth))
    log.info(`active — ${knowledgeBase.name} (${knowledgeBase.id}) in ${knowledgeBase.region}`)
  }
  log.info('request signing — V11-HMAC-SHA256 with AK/SK from the AgentArts SDK credential chain')
  applyTools(ctx, gateways, config.knowledgeBases)

  // The prompt registry is read without a hard dependency; `ctx.effect` makes
  // the section disappear when the plugin unloads.
  const systemPrompt = typeof ctx.get === 'function' ? ctx.get('systemPrompt') : undefined
  if (systemPrompt !== undefined && typeof systemPrompt.section === 'function') {
    ctx.effect(
      () =>
        systemPrompt.section({
          name: 'tool:knowledge_query',
          order: PROMPT_ORDER,
          text: toolPrompt(),
          interpolate: false,
        }),
      `${name}: prompt section`,
    )
  }
}
