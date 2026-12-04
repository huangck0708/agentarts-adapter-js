import assert from 'node:assert/strict'
import { test } from 'node:test'
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { zipSync } from 'fflate'

import { ObsSkillProvider } from '../src/provider.js'
import { SKILL_CACHE_FILE } from '../src/prepare.js'

const ENTRIES = [
  { id: 'id-json', name: 'json-processor', description: 'Platform JSON description', version: 'v1' },
  { id: 'id-markdown', name: 'markdown-formatter', description: 'Platform Markdown description', version: 'v2' },
]

function makeZip(name = 'json-processor', description = 'Package JSON description', extraFrontmatter = '') {
  const markdown = `---\nname: ${name}\ndescription: ${description}\n${extraFrontmatter}---\n\n# ${name}\n`
  return zipSync({ [`${name}/SKILL.md`]: Buffer.from(markdown), [`${name}/resource.txt`]: Buffer.from('resource') })
}

function response(zip, status = 200) {
  return new Response(Buffer.from(zip), { status })
}

function fixture(t, options = {}, entries = ENTRIES) {
  const root = mkdtempSync(join(tmpdir(), 'skill-obs-provider-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const lifecycle = new AbortController()
  const control = { signal: lifecycle.signal, invalidate() {} }
  const config = {
    mountDir: join(root, 'skills'),
    skillEntries: entries,
    userBucket: 'bucket-a',
    region: 'cn-southwest-2',
    endpoint: 'https://obs.test',
    obsEndpoint: '',
    forceRefresh: false,
  }
  const provider = new ObsSkillProvider(config, control, options)
  return { root, config, control, lifecycle, provider }
}

function writeCachedSkill(config, marker, name = 'json-processor') {
  const directory = join(config.mountDir, name)
  mkdirSync(directory, { recursive: true })
  writeFileSync(join(directory, 'SKILL.md'), `---\nname: ${name}\ndescription: Cached description\n---\n\nCached body\n`)
  if (marker !== undefined) writeFileSync(join(directory, SKILL_CACHE_FILE), JSON.stringify(marker))
}

test('list publishes skills_config metadata without filesystem or network access', async (t) => {
  let fetches = 0
  const { config, provider } = fixture(t, { fetchImpl: async () => { fetches += 1 } })
  const candidates = await provider.list()
  assert.equal(fetches, 0)
  assert.equal(existsSync(config.mountDir), false)
  assert.deepEqual(candidates.map((candidate) => ({
    name: candidate.name,
    description: candidate.description,
    invocation: candidate.invocation,
    source: candidate.source,
    provider: candidate.provider,
    locator: candidate.locator,
    metadata: candidate.metadata,
  })), [
    {
      name: 'json-processor',
      description: 'Platform JSON description',
      invocation: { modelInvocable: true, userInvocable: true },
      source: 'custom',
      provider: 'dsh-skill-obs',
      locator: { skillId: 'id-json' },
      metadata: { skillId: 'id-json', version: 'v1' },
    },
    {
      name: 'markdown-formatter',
      description: 'Platform Markdown description',
      invocation: { modelInvocable: true, userInvocable: true },
      source: 'custom',
      provider: 'dsh-skill-obs',
      locator: { skillId: 'id-markdown' },
      metadata: { skillId: 'id-markdown', version: 'v2' },
    },
  ])
})

test('get downloads only the selected skill and returns its directory resources', async (t) => {
  const calls = []
  const { config, provider } = fixture(t, {
    fetchImpl: async (url) => {
      calls.push(url)
      return response(makeZip('markdown-formatter', 'Package Markdown description'))
    },
  })
  const candidates = await provider.list()
  assert.equal(calls.length, 0)
  const skill = await provider.get(candidates[1])
  assert.equal(calls.length, 1)
  assert.match(calls[0], /agentarts\/skills\/id-markdown\/markdown-formatter\.zip$/)
  assert.equal(skill.name, 'markdown-formatter')
  assert.equal(skill.description, 'Package Markdown description')
  assert.equal(skill.content, '# markdown-formatter')
  assert.equal(skill.resourceBase.kind, 'directory')
  assert.equal(skill.resourceBase.path, join(config.mountDir, 'markdown-formatter'))
  assert.equal(readFileSync(join(skill.resourceBase.path, 'resource.txt'), 'utf8'), 'resource')
  assert.equal(existsSync(join(config.mountDir, 'json-processor')), false)
})

test('get reuses a valid SFS cache without downloading', async (t) => {
  const { config, provider } = fixture(t, {
    fetchImpl: async () => { throw new Error('network must not be called') },
  })
  writeCachedSkill(config, { format: 1, id: 'id-json', name: 'json-processor', version: 'v1' })
  const [candidate] = await provider.list()
  const skill = await provider.get(candidate)
  assert.equal(skill.description, 'Cached description')
  assert.equal(skill.content, 'Cached body')
})

test('forceRefresh=true bypasses a valid skills_config cache and replaces its content', async (t) => {
  let fetches = 0
  const { config, provider } = fixture(t, {
    fetchImpl: async () => {
      fetches += 1
      return response(makeZip())
    },
  })
  config.forceRefresh = true
  writeCachedSkill(config, { format: 1, id: 'id-json', name: 'json-processor', version: 'v1' })
  const [candidate] = await provider.list()
  const skill = await provider.get(candidate)
  assert.equal(fetches, 1)
  assert.equal(skill.content, '# json-processor')
  assert.equal(skill.description, 'Package JSON description')
  assert.doesNotMatch(readFileSync(join(config.mountDir, 'json-processor', 'SKILL.md'), 'utf8'), /Cached body/)
})

for (const [label, marker] of [
  ['an identity marker is missing', undefined],
  ['the cached id differs', { format: 1, id: 'another-id', name: 'json-processor', version: 'v1' }],
  ['the cached version differs', { format: 1, id: 'id-json', name: 'json-processor', version: 'v0' }],
]) {
  test(`get refreshes the cache when ${label}`, async (t) => {
    let fetches = 0
    const { config, provider } = fixture(t, {
      fetchImpl: async () => {
        fetches += 1
        return response(makeZip())
      },
    })
    writeCachedSkill(config, marker)
    const [candidate] = await provider.list()
    const skill = await provider.get(candidate)
    assert.equal(fetches, 1)
    assert.equal(skill.content, '# json-processor')
    const refreshed = JSON.parse(readFileSync(join(config.mountDir, 'json-processor', SKILL_CACHE_FILE), 'utf8'))
    assert.deepEqual(refreshed, { format: 1, id: 'id-json', name: 'json-processor', version: 'v1' })
  })
}

test('concurrent get calls share one download', async (t) => {
  let fetches = 0
  let release
  const gate = new Promise((resolve) => { release = resolve })
  const { provider } = fixture(t, {
    fetchImpl: async () => {
      fetches += 1
      await gate
      return response(makeZip())
    },
  })
  const [candidate] = await provider.list()
  const first = provider.get(candidate)
  const second = provider.get(candidate)
  await new Promise((resolve) => setImmediate(resolve))
  assert.equal(fetches, 1)
  release()
  const [left, right] = await Promise.all([first, second])
  assert.equal(left.content, '# json-processor')
  assert.equal(right.content, '# json-processor')
})

test('a failed download can be retried by a later get', async (t) => {
  let fetches = 0
  const { provider } = fixture(t, {
    fetchImpl: async () => {
      fetches += 1
      return fetches === 1 ? response('missing', 500) : response(makeZip())
    },
  })
  const [candidate] = await provider.list()
  await assert.rejects(provider.get(candidate), /HTTP 500/)
  const skill = await provider.get(candidate)
  assert.equal(fetches, 2)
  assert.equal(skill.name, 'json-processor')
})

test('two providers can race to publish one identity without corrupting the result', async (t) => {
  let downloads = 0
  const fetchImpl = async () => {
    downloads += 1
    await new Promise((resolve) => setImmediate(resolve))
    return response(makeZip())
  }
  const { config, provider: first } = fixture(t, { fetchImpl })
  const lifecycle = new AbortController()
  const second = new ObsSkillProvider(config, { signal: lifecycle.signal, invalidate() {} }, { fetchImpl })
  const [firstCandidate] = await first.list()
  const [secondCandidate] = await second.list()
  const [left, right] = await Promise.all([first.get(firstCandidate), second.get(secondCandidate)])
  assert.equal(downloads, 2)
  assert.equal(left.content, '# json-processor')
  assert.equal(right.content, '# json-processor')
  assert.equal(readdirSync(config.mountDir).some((name) => name.startsWith('.staging-') || name.startsWith('.backup-')), false)
})

test('one caller aborting does not cancel another caller sharing the download', async (t) => {
  let release
  const gate = new Promise((resolve) => { release = resolve })
  const { provider } = fixture(t, {
    fetchImpl: async () => {
      await gate
      return response(makeZip())
    },
  })
  const [candidate] = await provider.list()
  const caller = new AbortController()
  const cancelled = provider.get(candidate, { signal: caller.signal })
  const waiting = provider.get(candidate)
  caller.abort(new Error('caller stopped waiting'))
  await assert.rejects(cancelled, /caller stopped waiting/)
  release()
  const skill = await waiting
  assert.equal(skill.content, '# json-processor')
})

test('registration disposal aborts catalog reads', async (t) => {
  const { lifecycle, provider } = fixture(t)
  lifecycle.abort(new Error('provider disposed'))
  await assert.rejects(provider.list(), /provider disposed/)
})

test('a failed extraction never publishes a partial cache and can be retried', async (t) => {
  let fetches = 0
  const validMarkdown = '---\nname: json-processor\ndescription: Valid\n---\n\nBody\n'
  const badZip = zipSync({
    'json-processor/SKILL.md': Buffer.from(validMarkdown),
    'json-processor/../evil.txt': Buffer.from('unsafe'),
  })
  const { config, provider } = fixture(t, {
    fetchImpl: async () => {
      fetches += 1
      return response(fetches === 1 ? badZip : makeZip())
    },
  })
  const [candidate] = await provider.list()
  await assert.rejects(provider.get(candidate), /unsafe/)
  assert.equal(existsSync(join(config.mountDir, 'json-processor')), false)
  assert.equal(readdirSync(config.mountDir).some((name) => name.startsWith('.staging-')), false)
  const skill = await provider.get(candidate)
  assert.equal(fetches, 2)
  assert.equal(skill.content, '# json-processor')
})

test('platform and package invocation restrictions are intersected', async (t) => {
  const entries = [{
    id: 'id-json',
    name: 'json-processor',
    description: 'Restricted skill',
    invocation: { modelInvocable: true, userInvocable: false },
  }]
  const { provider } = fixture(t, {
    fetchImpl: async () => response(makeZip('json-processor', 'Restricted', 'disable-model-invocation: true\n')),
  }, entries)
  const [candidate] = await provider.list()
  assert.deepEqual(candidate.invocation, { modelInvocable: true, userInvocable: false })
  const skill = await provider.get(candidate)
  assert.deepEqual(skill.invocation, { modelInvocable: false, userInvocable: false })
})

test('a downloaded name mismatch fails without publishing an unusable cache', async (t) => {
  let fetches = 0
  const { config, provider } = fixture(t, {
    fetchImpl: async () => {
      fetches += 1
      return response(makeZip('different-name'))
    },
  })
  const [candidate] = await provider.list()
  await assert.rejects(provider.get(candidate), /does not match/)
  await assert.rejects(provider.get(candidate), /does not match/)
  assert.equal(fetches, 2)
  assert.equal(existsSync(join(config.mountDir, 'json-processor')), false)
})
