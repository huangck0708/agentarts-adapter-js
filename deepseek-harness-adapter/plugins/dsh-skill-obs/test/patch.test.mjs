import assert from 'node:assert/strict'
import { test } from 'node:test'
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { parse } from 'yaml'

const patches = parse(readFileSync(fileURLToPath(new URL('../cordis.patch.yml', import.meta.url)), 'utf8'), {
  schema: 'core',
  customTags: [{ tag: 'tag:yaml.org,2002:js', resolve: (source) => ({ __jsExpr: source }) }],
})

function evaluate(expression, env) {
  return new Function('process', `return (${expression})`)({ env })
}

function filesystemDirectories(env) {
  return evaluate(patches[1].config.customSkillDirs.__jsExpr, env)
}

test('patch injects the legacy mount directory only when skills_config is absent', () => {
  assert.deepEqual(filesystemDirectories({ AGENTRUN_DIR: '/opt/agentarts' }), ['/opt/agentarts/skills'])
  assert.deepEqual(filesystemDirectories({
    AGENTRUN_DIR: '/opt/agentarts',
    agent_metadata: JSON.stringify({ skills: 'id:legacy-skill:v1' }),
  }), ['/opt/agentarts/skills'])
  assert.deepEqual(filesystemDirectories({
    AGENTRUN_DIR: '/opt/agentarts',
    agent_metadata: JSON.stringify({ skills_config: { id: { name: 'lazy-skill', description: 'Lazy' } } }),
  }), [])
  assert.deepEqual(filesystemDirectories({
    agent_metadata: JSON.stringify({ agent_metadata: { skills_config: {} } }),
  }), [])
  assert.deepEqual(filesystemDirectories({ AGENTRUN_SKILLS_CONFIG: '{}' }), [])
})

test('patch enables the plugin for the dedicated skills_config environment variable', () => {
  const enabled = patches[0].insert[0].config.enabled.__jsExpr
  assert.equal(evaluate(enabled, {}), false)
  assert.equal(evaluate(enabled, { AGENTRUN_SKILLS_CONFIG: '{}' }), true)
  assert.equal(evaluate(enabled, { AGENTRUN_SKILLS: 'id:legacy-skill:v1' }), true)
})
