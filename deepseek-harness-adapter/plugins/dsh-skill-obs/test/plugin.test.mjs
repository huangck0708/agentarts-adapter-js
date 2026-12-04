import assert from 'node:assert/strict'
import { test } from 'node:test'
import { existsSync, mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { zipSync } from 'fflate'

import { apply, inject } from '../index.js'

function context(registrations = []) {
  return {
    logger: { info() {}, warn() {} },
    skills: {
      registerProvider(create) {
        const lifecycle = new AbortController()
        const provider = create({ signal: lifecycle.signal, invalidate() {} })
        registrations.push(provider)
        return () => lifecycle.abort()
      },
    },
  }
}

function tempDir(t) {
  const directory = mkdtempSync(join(tmpdir(), 'skill-obs-plugin-'))
  t.after(() => rmSync(directory, { recursive: true, force: true }))
  return directory
}

test('apply registers a lazy provider for skills_config without downloading', async (t) => {
  const root = tempDir(t)
  const registrations = []
  let fetches = 0
  await apply(context(registrations), {
    enabled: true,
    mountDir: join(root, 'skills'),
    endpoint: 'https://obs.test',
    userBucket: 'bucket-a',
    skillsConfig: { 'id-1': { name: 'json-processor', description: 'Format JSON', version: 'v1' } },
  }, { fetchImpl: async () => { fetches += 1 } })
  assert.deepEqual(inject, ['skills'])
  assert.equal(registrations.length, 1)
  assert.equal(fetches, 0)
  assert.equal(existsSync(join(root, 'skills')), false)
  const candidates = await registrations[0].list()
  assert.equal(candidates[0].description, 'Format JSON')
})

test('apply retains eager preparation for legacy id:name:version skills', async (t) => {
  const root = tempDir(t)
  const registrations = []
  let fetches = 0
  const markdown = '---\nname: json-processor\ndescription: Legacy skill\n---\n\nLegacy body\n'
  const zip = zipSync({ 'json-processor/SKILL.md': Buffer.from(markdown) })
  await apply(context(registrations), {
    enabled: true,
    mountDir: join(root, 'skills'),
    endpoint: 'https://obs.test',
    userBucket: 'bucket-a',
    skills: 'id-1:json-processor:v1',
  }, {
    fetchImpl: async () => {
      fetches += 1
      return new Response(Buffer.from(zip))
    },
  })
  assert.equal(registrations.length, 0)
  assert.equal(fetches, 1)
  assert.equal(existsSync(join(root, 'skills', 'json-processor', 'SKILL.md')), true)
})
