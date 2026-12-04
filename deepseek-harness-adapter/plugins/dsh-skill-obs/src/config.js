/**
 * Configuration resolution for the OBS skill downloader.
 *
 * Sources, in priority order:
 *   1. the bundle row's config (mountDir / skills / skillsConfig / userBucket / region / endpoint)
 *   2. `agent_metadata` JSON injected by the Adapter (`skills`, `skills_config`, `user_bucket`)
 *   3. dedicated env vars (AGENTRUN_SKILLS, AGENTRUN_SKILLS_CONFIG, AGENTRUN_USER_BUCKET)
 *
 * @module dsh-skill-obs/config
 */

export const AGENTRUN_DIR_ENV = 'AGENTRUN_DIR'
export const SKILLS_ENV = 'AGENTRUN_SKILLS'
export const SKILLS_CONFIG_ENV = 'AGENTRUN_SKILLS_CONFIG'
export const USER_BUCKET_ENV = 'AGENTRUN_USER_BUCKET'
export const OBS_ENDPOINT_ENV = 'AGENTRUN_SKILLS_OBS_ENDPOINT'
export const DEFAULT_MOUNT_DIR = '/home/agentarts/skills'

function asString(value, fallback = '') {
  return typeof value === 'string' ? value.trim() : fallback
}

/** Skills live under `<AGENTRUN_DIR>/skills` (e.g. AGENTRUN_DIR=D:\ → D:/skills, equivalent on Windows). */
export function skillsDirFrom(baseDir) {
  const dir = asString(baseDir)
  if (dir === '') return ''
  return dir.replace(/[\\/]+$/, '') + '/skills'
}

/**
 * Parse the OBS form of skills: "skillId:skillName:skillVer, ...".
 *
 * @param {string} raw - skills metadata string
 * @returns {Array<{id: string, name: string, version?: string}>} parsed references
 */
export function parseSkillRefs(raw) {
  const text = asString(raw)
  if (text === '' || !text.includes(':')) return []
  // Local directory forms (Windows drive letters, POSIX paths) are not OBS references.
  if (/^[A-Za-z]:[\\/]/.test(text) || text.includes('/') || text.includes('\\')) return []
  const refs = []
  for (const entry of text.split(',')) {
    const trimmed = entry.trim()
    if (trimmed === '') continue
    const parts = trimmed.split(':')
    if (parts.length < 2) throw new Error(`invalid skill reference "${trimmed}" (expected id:name[:version])`)
    const [id, name, version] = parts
    if (!id || !name) throw new Error(`invalid skill reference "${trimmed}" (empty id or name)`)
    refs.push({ id, name, ...(version ? { version } : {}) })
  }
  return refs
}

const SKILL_NAME = /^[a-z0-9]+(?:-[a-z0-9]+)*$/

function isRecord(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function requiredConfigString(record, key, source) {
  const value = record[key]
  if (typeof value !== 'string' || value.trim() === '') {
    throw new Error(`${source}.${key} must be a non-empty string`)
  }
  return value.trim()
}

function parseInvocationConfig(raw, source) {
  if (raw === undefined) return undefined
  if (!isRecord(raw)) throw new Error(`${source}.invocation must be an object`)
  for (const key of ['modelInvocable', 'userInvocable']) {
    if (raw[key] !== undefined && typeof raw[key] !== 'boolean') {
      throw new Error(`${source}.invocation.${key} must be a boolean`)
    }
  }
  return {
    modelInvocable: raw.modelInvocable !== false,
    userInvocable: raw.userInvocable !== false,
  }
}

/**
 * Parse the metadata-rich skill map into provider references.
 *
 * @param {unknown} raw - skills_config object, or its JSON representation
 * @returns {Array<{id: string, name: string, description: string, version?: string, invocation?: {modelInvocable: boolean, userInvocable: boolean}}>}
 */
export function parseSkillsConfig(raw) {
  if (raw === undefined || raw === null || raw === '') return []
  let value = raw
  if (typeof raw === 'string') {
    try {
      value = JSON.parse(raw)
    } catch (error) {
      throw new Error(`skills_config must be valid JSON: ${error instanceof Error ? error.message : String(error)}`)
    }
  }
  if (!isRecord(value)) throw new Error('skills_config must be an object keyed by skill id')
  const refs = []
  const names = new Set()
  for (const [key, entry] of Object.entries(value)) {
    const id = key.trim()
    if (id === '') throw new Error('skills_config contains an empty skill id')
    const source = `skills_config.${id}`
    if (!isRecord(entry)) throw new Error(`${source} must be an object`)
    const name = requiredConfigString(entry, 'name', source)
    const description = requiredConfigString(entry, 'description', source)
    if (!SKILL_NAME.test(name)) throw new Error(`${source}.name is not a valid kebab-case skill name: "${name}"`)
    if (names.has(name)) throw new Error(`skills_config contains duplicate skill name "${name}"`)
    names.add(name)
    const rawVersion = entry.version
    if (rawVersion !== undefined && rawVersion !== null && typeof rawVersion !== 'string') {
      throw new Error(`${source}.version must be a string`)
    }
    const version = typeof rawVersion === 'string' ? rawVersion.trim() : ''
    const invocation = parseInvocationConfig(entry.invocation, source)
    refs.push({
      id,
      name,
      description,
      ...(version !== '' ? { version } : {}),
      ...(invocation !== undefined ? { invocation } : {}),
    })
  }
  return refs
}

/**
 * Read skills/skills_config/user_bucket out of the Adapter-injected agent_metadata JSON.
 *
 * @param {Record<string, string|undefined>} env
 * @returns {{skills?: string, skillsConfig?: unknown, userBucket?: string}}
 */
export function fromAgentMetadata(env) {
  const raw = env.agent_metadata
  if (typeof raw !== 'string' || raw === '') return {}
  try {
    const parsed = JSON.parse(raw)
    const metadata = parsed?.agent_metadata ?? parsed
    if (!isRecord(metadata)) return {}
    return {
      ...(typeof metadata.skills === 'string' ? { skills: metadata.skills } : {}),
      ...(Object.hasOwn(metadata, 'skills_config') ? { skillsConfig: metadata.skills_config } : {}),
      ...(typeof metadata.user_bucket === 'string' ? { userBucket: metadata.user_bucket } : {}),
    }
  } catch {
    return {}
  }
}

/**
 * Resolve a raw bundle config plus the process environment into one config.
 *
 * @param {object|undefined} raw - the row's config from cordis.patch.yml
 * @param {Record<string, string|undefined>} [env]
 * @returns {object} resolved configuration
 */
export function resolveConfig(raw, env = process.env) {
  const r = raw !== null && typeof raw === 'object' ? raw : {}
  const metadata = fromAgentMetadata(env)
  const skillsConfig = r.skillsConfig ?? metadata.skillsConfig ?? env[SKILLS_CONFIG_ENV]
  const hasSkillsConfig = skillsConfig !== undefined && skillsConfig !== null && skillsConfig !== ''
  return {
    enabled: typeof r.enabled === 'boolean' ? r.enabled : true,
    mountDir: asString(r.mountDir) || skillsDirFrom(env[AGENTRUN_DIR_ENV]) || DEFAULT_MOUNT_DIR,
    skills: asString(r.skills) || asString(metadata.skills) || asString(env[SKILLS_ENV]),
    // Defined (including an empty list) selects the metadata-driven provider over legacy skills.
    skillEntries: hasSkillsConfig ? parseSkillsConfig(skillsConfig) : undefined,
    userBucket: asString(r.userBucket) || asString(metadata.userBucket) || asString(env[USER_BUCKET_ENV]),
    region:
      asString(r.region) ||
      asString(env.HUAWEICLOUD_SDK_REGION) ||
      asString(env.HUAWEICLOUD_REGION) ||
      asString(env.OS_REGION_NAME) ||
      'cn-southwest-2',
    // Test/demo hook: scheme://host override that skips cloud signing entirely.
    endpoint: asString(r.endpoint) || asString(env[OBS_ENDPOINT_ENV]),
    // Real OBS service endpoint (virtual-hosted style), injected by the platform.
    obsEndpoint: asString(r.obsEndpoint) || asString(env.OBS_ENDPOINT),
    // Default: reuse a valid extracted skill (cache). Set forceRefresh=true (or AGENTRUN_SKILLS_FORCE_REFRESH=1)
    // to force a full re-download whenever the skill is prepared.
    forceRefresh: typeof r.forceRefresh === 'boolean' ? r.forceRefresh : false,
  }
}
