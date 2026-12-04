/**
 * Metadata-backed OBS skill provider. Listing is local and synchronous in
 * effect; archive download and extraction happen only when a skill is loaded.
 *
 * @module dsh-skill-obs/provider
 */

import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { parse } from 'yaml'

import { prepareOne } from './prepare.js'

const PROVIDER_NAME = 'dsh-skill-obs'
// Project roots (100/200) still win. This provider wins over the legacy
// filesystem mirror (300), which may also see an already-extracted archive.
const OBS_SKILL_RANK = 250
const DEFAULT_INVOCATION = Object.freeze({ modelInvocable: true, userInvocable: true })

function throwIfAborted(signal) {
  if (signal?.aborted) throw signal.reason ?? new Error('skill lookup aborted')
}

function combineSignals(...signals) {
  const present = signals.filter((signal) => signal !== undefined)
  if (present.length === 0) return undefined
  return present.length === 1 ? present[0] : AbortSignal.any(present)
}

/** Wait for shared work without letting one caller's abort cancel the shared download. */
function waitWithAbort(promise, signal) {
  throwIfAborted(signal)
  if (signal === undefined) return promise
  return new Promise((resolve, reject) => {
    const onAbort = () => {
      signal.removeEventListener('abort', onAbort)
      reject(signal.reason ?? new Error('skill lookup aborted'))
    }
    signal.addEventListener('abort', onAbort, { once: true })
    promise.then(
      (value) => {
        signal.removeEventListener('abort', onAbort)
        resolve(value)
      },
      (error) => {
        signal.removeEventListener('abort', onAbort)
        reject(error)
      },
    )
  })
}

function isRecord(value) {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
}

function frontmatterBoolean(data, key) {
  if (!Object.hasOwn(data, key)) return undefined
  const value = data[key]
  if (value === undefined) return undefined
  if (typeof value === 'boolean') return value
  if (value === 1 || value === '1') return true
  if (value === 0 || value === '0') return false
  if (typeof value === 'string') {
    switch (value.toLowerCase()) {
      case 'true':
      case 'yes':
      case 'on':
        return true
      case 'false':
      case 'no':
      case 'off':
        return false
    }
  }
  throw new TypeError(`frontmatter field "${key}" must be a boolean`)
}

function parseInvocation(data) {
  for (const [legacy, canonical] of [
    ['disableModelInvocation', 'disable-model-invocation'],
    ['modelInvocable', 'disable-model-invocation'],
    ['userInvocable', 'user-invocable'],
  ]) {
    if (Object.hasOwn(data, legacy)) throw new Error(`frontmatter field "${legacy}" is unsupported; use "${canonical}"`)
  }
  const disableModelInvocation = frontmatterBoolean(data, 'disable-model-invocation')
  const userInvocable = frontmatterBoolean(data, 'user-invocable')
  return {
    modelInvocable: disableModelInvocation !== true,
    userInvocable: userInvocable !== false,
  }
}

/** Parse the extracted SKILL.md into the definition expected by ctx.skills. */
function readDefinition(directory, candidate, providerName) {
  const path = join(directory, 'SKILL.md')
  const raw = readFileSync(path, 'utf8')
  const match = raw.match(/^---\r?\n([\s\S]*?)\r?\n---(?=\r?\n|$)/)
  if (match === null) throw new Error('missing YAML frontmatter')
  let data
  try {
    data = parse(match[1], { logLevel: 'silent' })
  } catch (error) {
    throw new Error(`invalid YAML frontmatter: ${error instanceof Error ? error.message : String(error)}`)
  }
  if (!isRecord(data)) throw new Error('frontmatter is not a mapping')
  if (typeof data.name !== 'string' || data.name.trim() === '') throw new Error('frontmatter requires name')
  if (data.name !== candidate.name) return undefined
  if (typeof data.description !== 'string' || data.description.length === 0) {
    throw new Error('frontmatter requires description')
  }
  if (data.whenToUse !== undefined && typeof data.whenToUse !== 'string') {
    throw new Error('frontmatter whenToUse must be a string')
  }
  const invocation = parseInvocation(data)
  return {
    name: data.name,
    description: data.description,
    ...(data.whenToUse !== undefined ? { whenToUse: data.whenToUse } : {}),
    invocation: {
      modelInvocable: candidate.invocation.modelInvocable && invocation.modelInvocable,
      userInvocable: candidate.invocation.userInvocable && invocation.userInvocable,
    },
    source: candidate.source,
    provider: providerName,
    resourceBase: { kind: 'directory', path: directory },
    path,
    ...(isRecord(data.metadata) ? { metadata: data.metadata } : {}),
    content: raw.slice(match[0].length).replace(/^\r?\n/, '').trim(),
  }
}

/**
 * One provider for the entries declared by skills_config.
 *
 * The in-flight map belongs to this registration, not the module. Concurrent
 * callers share a download, while each caller retains independent cancellation.
 */
export class ObsSkillProvider {
  constructor(config, control, options = {}) {
    this.name = PROVIDER_NAME
    this.config = config
    this.control = control
    this.options = options
    this.log = options.log
    this.references = new Map((config.skillEntries ?? []).map((ref) => [ref.id, ref]))
    this.pending = new Map()
    this.candidates = [...this.references.values()].map((ref) => ({
      name: ref.name,
      description: ref.description,
      invocation: ref.invocation ?? DEFAULT_INVOCATION,
      source: 'custom',
      provider: this.name,
      rank: OBS_SKILL_RANK,
      locator: { skillId: ref.id },
      metadata: { skillId: ref.id, ...(ref.version !== undefined ? { version: ref.version } : {}) },
    }))
  }

  /** Return the platform-authored catalog without touching OBS or the mount directory. */
  async list(options = {}) {
    throwIfAborted(combineSignals(options.signal, this.control.signal))
    return this.candidates
  }

  /** Materialize one selected skill, then read its repaired SKILL.md. */
  async get(candidate, options = {}) {
    const signal = combineSignals(options.signal, this.control.signal)
    throwIfAborted(signal)
    const skillId = isRecord(candidate?.locator) ? candidate.locator.skillId : undefined
    const ref = typeof skillId === 'string' ? this.references.get(skillId) : undefined
    if (ref === undefined || candidate.name !== ref.name) return undefined

    let pending = this.pending.get(ref.id)
    if (pending === undefined) {
      pending = prepareOne(this.config, ref, { ...this.options, signal: this.control.signal })
      this.pending.set(ref.id, pending)
      const clear = () => {
        if (this.pending.get(ref.id) === pending) this.pending.delete(ref.id)
      }
      void pending.then(clear, clear)
    }
    const item = await waitWithAbort(pending, signal)
    throwIfAborted(signal)
    if (!item.ok) {
      const error = new Error(`OBS skill "${ref.name}" could not be prepared: ${item.error}`)
      this.log?.warn(error.message)
      throw error
    }
    if (item.dir === undefined) throw new Error(`OBS skill "${ref.name}" has no extraction directory`)
    try {
      return readDefinition(item.dir, candidate, this.name)
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error)
      this.log?.warn(`OBS skill "${ref.name}" could not be read: ${message}`)
      throw new Error(`OBS skill "${ref.name}" could not be read: ${message}`, { cause: error })
    }
  }
}
