import assert from 'node:assert/strict'
import { test } from 'node:test'

import {
  AGENTRUN_DIR_ENV,
  DEFAULT_MOUNT_DIR,
  SKILLS_CONFIG_ENV,
  parseSkillsConfig,
  resolveConfig,
  skillsDirFrom,
} from '../src/config.js'

test('skillsDirFrom appends the skills subdirectory under AGENTRUN_DIR', () => {
  assert.equal(skillsDirFrom('/home/agentarts'), '/home/agentarts/skills')
  assert.equal(skillsDirFrom('/home/agentarts/'), '/home/agentarts/skills')
  // Windows drive root: trailing separator is trimmed, then '/skills' is appended
  // (forward slash is equivalent to the backslash form on Windows).
  assert.equal(skillsDirFrom('D:\\'), 'D:/skills')
})

test('skillsDirFrom returns an empty string for a blank base directory', () => {
  assert.equal(skillsDirFrom(''), '')
  assert.equal(skillsDirFrom('   '), '')
})

test('resolveConfig derives mountDir from AGENTRUN_DIR with a skills suffix', () => {
  const config = resolveConfig({}, { [AGENTRUN_DIR_ENV]: '/opt/agentarts' })
  assert.equal(config.mountDir, '/opt/agentarts/skills')
})

test('resolveConfig prefers an explicit mountDir over AGENTRUN_DIR', () => {
  const config = resolveConfig({ mountDir: '/custom/skills' }, { [AGENTRUN_DIR_ENV]: '/opt/agentarts' })
  assert.equal(config.mountDir, '/custom/skills')
})

test('resolveConfig falls back to the default mount directory', () => {
  const config = resolveConfig({}, {})
  assert.equal(config.mountDir, DEFAULT_MOUNT_DIR)
  assert.equal(config.mountDir, '/home/agentarts/skills')
  assert.equal(config.skillEntries, undefined)
})

test('parseSkillsConfig reads the id-keyed metadata map and JSON strings', () => {
  const value = {
    'id-1': { name: 'json-processor', description: 'Format JSON', version: 'v1' },
    'id-2': { name: 'markdown-formatter', description: 'Format Markdown', version: 'v2' },
  }
  const expected = [
    { id: 'id-1', name: 'json-processor', description: 'Format JSON', version: 'v1' },
    { id: 'id-2', name: 'markdown-formatter', description: 'Format Markdown', version: 'v2' },
  ]
  assert.deepEqual(parseSkillsConfig(value), expected)
  assert.deepEqual(parseSkillsConfig(JSON.stringify(value)), expected)
})

test('parseSkillsConfig rejects malformed entries and ambiguous names', () => {
  assert.throws(() => parseSkillsConfig('{bad json'), /valid JSON/)
  assert.throws(() => parseSkillsConfig([]), /must be an object/)
  assert.throws(() => parseSkillsConfig({ id: { name: 'ok-name', description: '' } }), /description/)
  assert.throws(() => parseSkillsConfig({ id: { name: 'Bad Name', description: 'bad' } }), /kebab-case/)
  assert.throws(() => parseSkillsConfig({ id: { name: 'ok-name', description: 'ok', version: 1 } }), /version/)
  assert.throws(() => parseSkillsConfig({
    first: { name: 'same-name', description: 'first' },
    second: { name: 'same-name', description: 'second' },
  }), /duplicate skill name/)
})

test('parseSkillsConfig validates optional invocation controls', () => {
  assert.deepEqual(parseSkillsConfig({
    id: {
      name: 'restricted-skill',
      description: 'Restricted',
      invocation: { modelInvocable: false, userInvocable: true },
    },
  }), [{
    id: 'id',
    name: 'restricted-skill',
    description: 'Restricted',
    invocation: { modelInvocable: false, userInvocable: true },
  }])
  assert.throws(() => parseSkillsConfig({
    id: { name: 'restricted-skill', description: 'Restricted', invocation: { modelInvocable: 'no' } },
  }), /invocation.modelInvocable/)
})

test('resolveConfig prefers skills_config over legacy skills from wrapped agent_metadata', () => {
  const skillsConfig = { 'id-1': { name: 'json-processor', description: 'Format JSON', version: 'v1' } }
  const config = resolveConfig({}, {
    agent_metadata: JSON.stringify({
      agent_metadata: { skills: 'legacy:old-skill:v0', skills_config: skillsConfig, user_bucket: 'bucket-a' },
    }),
  })
  assert.deepEqual(config.skillEntries, [
    { id: 'id-1', name: 'json-processor', description: 'Format JSON', version: 'v1' },
  ])
  assert.equal(config.skills, 'legacy:old-skill:v0')
  assert.equal(config.userBucket, 'bucket-a')
})

test('resolveConfig accepts the dedicated skills_config environment variable', () => {
  const config = resolveConfig({}, {
    [SKILLS_CONFIG_ENV]: JSON.stringify({ id: { name: 'from-env', description: 'Environment skill' } }),
  })
  assert.deepEqual(config.skillEntries, [{ id: 'id', name: 'from-env', description: 'Environment skill' }])
})

test('resolveConfig gives bundle skillsConfig priority over metadata and validates it', () => {
  const config = resolveConfig(
    { skillsConfig: { direct: { name: 'direct-config', description: 'Direct bundle config' } } },
    { agent_metadata: JSON.stringify({ skills_config: { metadata: { name: 'metadata-skill', description: 'Metadata' } } }) },
  )
  assert.deepEqual(config.skillEntries, [{ id: 'direct', name: 'direct-config', description: 'Direct bundle config' }])
  assert.throws(() => resolveConfig({}, { agent_metadata: '{"skills_config":{"id":{"name":"bad"}}}' }), /description/)
})