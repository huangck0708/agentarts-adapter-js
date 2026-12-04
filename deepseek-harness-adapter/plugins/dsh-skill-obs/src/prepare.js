/**
 * Skill materialization: download declared zips, extract and validate them in a
 * staging directory, then publish the complete skill into the mount directory.
 *
 * Per-skill failures are collected into the returned summary instead of
 * aborting the launch; the caller decides how to surface them.
 *
 * @module dsh-skill-obs/prepare
 */

import { randomUUID } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'

import { parseSkillRefs } from './config.js'
import { fixFrontmatter, validateFrontmatter } from './frontmatter.js'
import { obsObjectKey, resolveObsCredentials, createObsClient, AK_ENV, SK_ENV } from './obs.js'
import { assertSafeEntry, readZipEntries, MAX_TOTAL_BYTES } from './zip.js'

/** Identity marker written beside SKILL.md for metadata-driven skills. */
export const SKILL_CACHE_FILE = '.dsh-skill-obs.json'

/** True when targetDir holds a valid SKILL.md for the requested name. */
function hasValidSkillMd(skillMdPath, expectedName) {
  if (!existsSync(skillMdPath)) return false
  try {
    const raw = readFileSync(skillMdPath, 'utf8')
    const match = raw.match(/^---\r?\n([\s\S]*?)\r?\n---/)
    if (match === null) return false
    return validateFrontmatter(match[1], expectedName) === undefined
  } catch {
    return false
  }
}

/** Legacy caches predate identity markers; skills_config caches require an exact id/name/version match. */
function hasValidCache(targetDir, ref) {
  if (!hasValidSkillMd(join(targetDir, 'SKILL.md'), ref.name)) return false
  if (ref.description === undefined) return true
  try {
    const marker = JSON.parse(readFileSync(join(targetDir, SKILL_CACHE_FILE), 'utf8'))
    return marker?.format === 1
      && marker.id === ref.id
      && marker.name === ref.name
      && (marker.version ?? '') === (ref.version ?? '')
  } catch {
    return false
  }
}

function hasErrorCode(error, code) {
  return typeof error === 'object' && error !== null && 'code' in error && error.code === code
}

/**
 * Publish a fully validated directory, reusing another process's valid result.
 * An existing directory is moved aside until the staged rename succeeds.
 */
function publishSkill(stagedDir, targetDir, ref, forceRefresh) {
  if (forceRefresh !== true && hasValidCache(targetDir, ref)) return { dir: targetDir, cached: true }
  const backup = join(dirname(targetDir), `.backup-${ref.name}-${randomUUID()}`)
  let movedExisting = false
  let preserveBackup = false
  try {
    try {
      renameSync(targetDir, backup)
      movedExisting = true
    } catch (error) {
      if (!hasErrorCode(error, 'ENOENT')) throw error
    }
    try {
      renameSync(stagedDir, targetDir)
      return { dir: targetDir, cached: false }
    } catch (error) {
      // Another process may have published the same identity while this one downloaded.
      if (hasValidCache(targetDir, ref)) return { dir: targetDir, cached: true }
      if (movedExisting && !existsSync(targetDir)) {
        try {
          renameSync(backup, targetDir)
          movedExisting = false
        } catch (restoreError) {
          preserveBackup = true
          throw new AggregateError([error, restoreError], `failed to publish or restore skill directory ${targetDir}`)
        }
      }
      throw error
    }
  } finally {
    if (!preserveBackup) rmSync(backup, { recursive: true, force: true })
  }
}

/**
 * Extract one downloaded zip into a mount directory.
 *
 * Layout A ("<name>/SKILL.md") extracts into the mount root; layout B
 * ("SKILL.md" at zip root) extracts into mount/<skillName>. Callers use a
 * staging mount and publish the returned directory after validation.
 *
 * @param {Buffer} bytes - raw zip bytes
 * @param {{name: string}} ref - skill reference
 * @param {string} mountDir - extraction root
 * @returns {string} directory that now contains SKILL.md
 */
export function extractZip(bytes, ref, mountDir) {
  const entries = readZipEntries(bytes)
  const skillMd = entries.map((entry) => entry.path).find((path) => path === 'SKILL.md' || path.endsWith('/SKILL.md'))
  if (skillMd === undefined) throw new Error('zip contains no SKILL.md')
  const prefix = skillMd.slice(0, skillMd.length - 'SKILL.md'.length)
  const targetRoot = prefix === '' ? ref.name : prefix.replace(/\/$/, '')
  if (targetRoot.includes('..') || targetRoot.startsWith('/')) throw new Error('unsafe skill root in zip')
  let total = 0
  for (const entry of entries) {
    if (prefix !== '' && !entry.path.startsWith(prefix)) continue
    const rel = prefix === '' ? entry.path : entry.path.slice(prefix.length)
    if (rel === '') continue
    assertSafeEntry(rel, entry.data.byteLength)
    total += entry.data.byteLength
    if (total > MAX_TOTAL_BYTES) throw new Error('zip expands beyond size limit')
    const dest = join(mountDir, targetRoot, rel)
    mkdirSync(dirname(dest), { recursive: true })
    writeFileSync(dest, entry.data)
  }
  return join(mountDir, targetRoot)
}

function throwIfAborted(signal) {
  if (signal?.aborted) throw signal.reason ?? new Error('skill preparation aborted')
}

function assertDownloadConfigured(config) {
  if (config.userBucket === '' && config.endpoint === '') {
    throw new Error('agent_metadata.user_bucket (or AGENTRUN_USER_BUCKET) is required with OBS skills')
  }
  mkdirSync(config.mountDir, { recursive: true })
}

/**
 * Download and materialize one skill, reusing a valid extracted copy by default.
 *
 * @param {object} config - resolved config from resolveConfig
 * @param {{id: string, name: string, description?: string, version?: string}} ref - skill reference
 * @param {{env?: Record<string, string|undefined>, fetchImpl?: typeof fetch, credentialFactory?: Function, obsClientFactory?: Function, signal?: AbortSignal, log?: {warn: Function}}} [options]
 * @returns {Promise<{id: string, name: string, ok: boolean, dir?: string, fixed: string[], cached?: boolean, error?: string}>}
 */
export async function prepareOne(config, ref, options = {}) {
  const env = options.env ?? process.env
  const fetchImpl = options.fetchImpl ?? fetch
  const mountDir = config.mountDir
  const targetDir = join(mountDir, ref.name)
  let zipPath
  let stagingRoot
  try {
    throwIfAborted(options.signal)
    if (config.forceRefresh !== true && hasValidCache(targetDir, ref)) {
      return { id: ref.id, name: ref.name, ok: true, dir: targetDir, fixed: [], cached: true }
    }
    assertDownloadConfigured(config)
    let bytes
    zipPath = join(mountDir, `.download-${ref.name}-${randomUUID()}.zip`)
    if (config.endpoint !== '') {
      // Test/demo endpoint: plain HTTP fetch, no cloud signing.
      const url = `${config.endpoint.replace(/\/$/, '')}/${obsObjectKey(ref)}`
      const response = await fetchImpl(url, { signal: options.signal })
      if (!response.ok) throw new Error(`download failed: HTTP ${response.status}`)
      bytes = Buffer.from(await response.arrayBuffer())
    } else {
      // Real OBS: ObsClient.getObject writes binary directly to SaveAsFile. Reading
      // InterfaceResult.Content would UTF-8-decode the zip and corrupt it.
      const credentials = await resolveObsCredentials(env, options.credentialFactory)
      throwIfAborted(options.signal)
      if (!credentials.ak || !credentials.sk) {
        throw new Error(`OBS download requires credentials via agentarts-sdk createCredential() or ${AK_ENV}/${SK_ENV}`)
      }
      const endpoint = config.obsEndpoint || `https://obs.${config.region}.myhuaweicloud.com`
      const client = (options.obsClientFactory ?? createObsClient)(credentials, endpoint)
      const result = await client.getObject({ Bucket: config.userBucket, Key: obsObjectKey(ref), SaveAsFile: zipPath })
      throwIfAborted(options.signal)
      if (result.CommonMsg.Status >= 300) {
        throw new Error(`download failed: OBS ${result.CommonMsg.Status}`)
      }
      bytes = readFileSync(zipPath)
    }
    throwIfAborted(options.signal)
    stagingRoot = join(mountDir, `.staging-${ref.name}-${randomUUID()}`)
    mkdirSync(stagingRoot, { recursive: true })
    const stagedDir = extractZip(bytes, ref, stagingRoot)
    const { fixed, error } = fixFrontmatter(join(stagedDir, 'SKILL.md'), ref.name)
    if (error !== undefined) throw new Error(error)
    if (ref.description !== undefined) {
      writeFileSync(join(stagedDir, SKILL_CACHE_FILE), JSON.stringify({
        format: 1,
        id: ref.id,
        name: ref.name,
        version: ref.version ?? '',
      }), { flag: 'wx' })
    }
    const published = publishSkill(stagedDir, targetDir, ref, config.forceRefresh)
    return {
      id: ref.id,
      name: ref.name,
      ok: true,
      dir: published.dir,
      fixed: published.cached ? [] : fixed,
      ...(published.cached ? { cached: true } : {}),
    }
  } catch (error) {
    return { id: ref.id, name: ref.name, ok: false, fixed: [], error: error instanceof Error ? error.message : String(error) }
  } finally {
    if (zipPath !== undefined) rmSync(zipPath, { force: true })
    if (stagingRoot !== undefined) rmSync(stagingRoot, { recursive: true, force: true })
  }
}

/**
 * Download and materialize every skill declared in the configuration.
 *
 * @param {object} config - resolved config from resolveConfig
 * @param {{env?: Record<string, string|undefined>, fetchImpl?: typeof fetch, credentialFactory?: Function, obsClientFactory?: Function, signal?: AbortSignal, log?: {warn: Function}}} [options]
 * @returns {Promise<{mountDir: string, dirs: string[], items: Array, warnings: string[]}>}
 */
export async function prepareAll(config, options = {}) {
  const mountDir = config.mountDir
  const refs = config.skillEntries ?? parseSkillRefs(config.skills)
  if (refs.length === 0) return { mountDir, dirs: [], items: [], warnings: [] }
  assertDownloadConfigured(config)
  const items = []
  const warnings = []

  for (const ref of refs) {
    const item = await prepareOne(config, ref, options)
    items.push(item)
    if (!item.ok) warnings.push(`skill ${ref.name}: ${item.error}`)
  }
  return { mountDir, dirs: [mountDir], items, warnings }
}
