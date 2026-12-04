/**
 * dsh-skill-obs — expose AgentArts skills backed by OBS archives.
 *
 * The metadata-rich `agent_metadata.skills_config` form registers a SkillProvider
 * during mount. Its catalog comes directly from the platform metadata, and each
 * archive is downloaded only when DSH calls `get()` for that skill. The legacy
 * `agent_metadata.skills` form has no descriptions, so it retains the original
 * eager download before the loader settles and lets skill-filesystem discover it.
 *
 * @module @agentarts/dsh-skill-obs
 */

import { resolveConfig } from './src/config.js'
import { prepareAll } from './src/prepare.js'
import { ObsSkillProvider } from './src/provider.js'
import { createLogger } from './src/log.js'

/** Cordis plugin name used by loader diagnostics. */
export const name = 'dsh-skill-obs'

/** The metadata-driven provider requires the skill registry during mount. */
export const inject = ['skills']

/**
 * Register the lazy provider, or preserve eager preparation for legacy metadata.
 *
 * @param {object} ctx - Cordis plugin context
 * @param {object} [rawConfig] - the row's config from cordis.patch.yml
 * @param {object} [options] - test hooks forwarded to the lazy provider
 */
export async function apply(ctx, rawConfig, options = {}) {
  const config = resolveConfig(rawConfig)
  const log = createLogger(ctx, name)
  if (!config.enabled) {
    log.info('disabled (enabled: false)')
    return
  }

  if (config.skillEntries !== undefined) {
    ctx.skills.registerProvider((control) => new ObsSkillProvider(config, control, { ...options, log }))
    log.info(`registered ${config.skillEntries.length} OBS skill(s) for lazy loading`)
    return
  }

  // Legacy id:name:version entries cannot build a catalog before download.
  // Keep awaiting their preparation so skill-filesystem sees the extracted files.
  const summary = await prepareAll(config, options).catch((error) => {
    log.warn(`prepare failed: ${error instanceof Error ? error.message : String(error)}`)
    return { mountDir: config.mountDir, dirs: [], items: [], warnings: [String(error)] }
  })
  for (const warning of summary.warnings) log.warn(warning)
  const failed = summary.items.filter((item) => !item.ok)
  if (failed.length > 0) {
    log.warn(`${failed.length}/${summary.items.length} skill(s) failed to prepare; see report`)
  } else if (summary.items.length > 0) {
    log.info(`prepared ${summary.items.length} skill(s) into ${summary.mountDir}`)
  }
}
