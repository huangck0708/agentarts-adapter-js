/**
 * Unit tests for configuration resolution.
 *
 * The knowledge base list follows the platform's `knowledge_config` shape:
 * an array of entries carrying `id`, `name`, `auth_type`, `endpoint` and
 * `search_config`.
 */

import test from 'node:test'
import assert from 'node:assert/strict'

import {
  resolveConfig,
  checkReady,
  parseKnowledgeBase,
  parseKnowledgeBases,
  parseConfigPayload,
  regionFromEndpoint,
  DEFAULT_TIMEOUT_MS,
  DEFAULT_TOP_K,
  DEFAULT_MIN_SCORE,
  DEFAULT_RERANK,
} from '../src/config.js'

const PLATFORM_ENTRY = {
  id: '123',
  name: '旅游指导手册',
  auth_type: 'IAM',
  endpoint: 'https://agentarts.cn-north-4.myhuaweicloud.com',
  search_config: { top_k: 8, min_score: 0.3, rerank: true },
}

// ── Parsing one entry ──

test('parseKnowledgeBase reads the platform entry shape', () => {
  const knowledgeBase = parseKnowledgeBase(PLATFORM_ENTRY)

  assert.equal(knowledgeBase.id, '123')
  assert.equal(knowledgeBase.name, '旅游指导手册')
  assert.equal(knowledgeBase.authType, 'IAM')
  assert.equal(knowledgeBase.endpoint, 'https://agentarts.cn-north-4.myhuaweicloud.com')
  assert.deepEqual(knowledgeBase.defaults, { topK: 8, minScore: 0.3, rerank: true })
})

test('parseKnowledgeBase falls back to the id for a missing name', () => {
  const knowledgeBase = parseKnowledgeBase({ id: 'kb-1' })

  assert.equal(knowledgeBase.name, 'kb-1')
  assert.equal(knowledgeBase.authType, 'IAM')
  assert.equal(knowledgeBase.endpoint, '')
})

test('parseKnowledgeBase applies the defaults for a missing search_config', () => {
  const knowledgeBase = parseKnowledgeBase({ id: 'kb-1' })

  assert.equal(knowledgeBase.defaults.topK, DEFAULT_TOP_K)
  assert.equal(knowledgeBase.defaults.minScore, DEFAULT_MIN_SCORE)
  assert.equal(knowledgeBase.defaults.rerank, DEFAULT_RERANK)
})

test('parseKnowledgeBase clamps the search defaults into range', () => {
  const knowledgeBase = parseKnowledgeBase({
    id: 'kb-1',
    search_config: { top_k: 5000, min_score: 5, rerank: false },
  })

  assert.equal(knowledgeBase.defaults.topK, 1000)
  assert.equal(knowledgeBase.defaults.minScore, 1)
})

test('parseKnowledgeBase omits an entry without an id', () => {
  assert.equal(parseKnowledgeBase({ name: 'no id' }), undefined)
  assert.equal(parseKnowledgeBase('not an object'), undefined)
  assert.equal(parseKnowledgeBase(undefined), undefined)
})

test('parseKnowledgeBases keeps the usable entries in order', () => {
  const parsed = parseKnowledgeBases([PLATFORM_ENTRY, { name: 'broken' }, { id: 'kb-2' }])

  assert.equal(parsed.length, 2)
  assert.equal(parsed[0].id, '123')
  assert.equal(parsed[1].id, 'kb-2')
})

test('parseKnowledgeBases keeps the first entry of a repeated id', () => {
  const parsed = parseKnowledgeBases([
    PLATFORM_ENTRY,
    { ...PLATFORM_ENTRY, name: '重复条目', endpoint: 'https://other.example' },
  ])

  assert.equal(parsed.length, 1)
  assert.equal(parsed[0].name, '旅游指导手册')
  assert.equal(parsed[0].endpoint, 'https://agentarts.cn-north-4.myhuaweicloud.com')
})

test('parseConfigPayload reads the platform JSON payload', () => {
  const parsed = parseConfigPayload(JSON.stringify([PLATFORM_ENTRY]))

  assert.equal(parsed.length, 1)
  assert.equal(parsed[0].name, '旅游指导手册')
})

test('parseConfigPayload ignores an unusable payload', () => {
  assert.deepEqual(parseConfigPayload(undefined), [])
  assert.deepEqual(parseConfigPayload(''), [])
  assert.deepEqual(parseConfigPayload('{not json'), [])
  assert.deepEqual(parseConfigPayload('{"id":"1"}'), [])
})

// ── Resolution ──

test('resolveConfig applies all defaults when no config is provided', () => {
  const config = resolveConfig(undefined, {})

  assert.equal(config.enabled, true)
  assert.deepEqual(config.knowledgeBases, [])
  assert.equal(config.timeoutMs, DEFAULT_TIMEOUT_MS)
})

test('resolveConfig reads the knowledge bases from the environment payload', () => {
  const config = resolveConfig(undefined, {
    DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([PLATFORM_ENTRY]),
  })

  assert.equal(config.knowledgeBases.length, 1)
  assert.equal(config.knowledgeBases[0].id, '123')
  assert.equal(config.knowledgeBases[0].defaults.topK, 8)
})

test('resolveConfig reads the knowledge bases from the bundle row', () => {
  const config = resolveConfig({ knowledgeBases: [PLATFORM_ENTRY] }, {})

  assert.equal(config.knowledgeBases.length, 1)
  assert.equal(config.knowledgeBases[0].id, '123')
})

test('the environment payload wins over the bundle row', () => {
  const config = resolveConfig(
    { knowledgeBases: [{ id: 'row' }] },
    { DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([PLATFORM_ENTRY]) },
  )

  assert.equal(config.knowledgeBases.length, 1)
  assert.equal(config.knowledgeBases[0].id, '123')
})

test('resolveConfig reads the enabled switch from the environment', () => {
  assert.equal(resolveConfig({}, { DSH_KNOWLEDGE_BASE_ENABLED: 'false' }).enabled, false)
  assert.equal(resolveConfig({}, { DSH_KNOWLEDGE_BASE_ENABLED: 'true' }).enabled, true)
  assert.equal(resolveConfig({ enabled: false }, {}).enabled, false)
})

test('resolveConfig reads the timeout from the environment', () => {
  assert.equal(resolveConfig({}, { DSH_KNOWLEDGE_BASE_TIMEOUT_MS: '8000' }).timeoutMs, 8000)
  assert.equal(resolveConfig({ timeoutMs: 4000 }, {}).timeoutMs, 4000)
  assert.equal(resolveConfig({ timeoutMs: '4000' }, {}).timeoutMs, 4000)
  assert.equal(resolveConfig({}, { DSH_KNOWLEDGE_BASE_TIMEOUT_MS: 'not-a-number' }).timeoutMs, DEFAULT_TIMEOUT_MS)
})

// ── Readiness ──

test('checkReady returns ok when a knowledge base is configured', () => {
  const config = resolveConfig(undefined, { DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([PLATFORM_ENTRY]) })

  assert.deepEqual(checkReady(config), { ok: true })
})

test('checkReady reports when no knowledge base is configured', () => {
  const result = checkReady(resolveConfig(undefined, {}))

  assert.equal(result.ok, false)
  assert.match(result.reason, /knowledge base/)
  assert.match(result.reason, /DSH_KNOWLEDGE_BASE_CONFIG/)
})

test('checkReady reports when a knowledge base has no endpoint', () => {
  const config = resolveConfig(undefined, {
    DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([{ id: 'kb-1' }]),
  })

  const result = checkReady(config)
  assert.equal(result.ok, false)
  assert.match(result.reason, /endpoint/)
})

test('checkReady reports when a knowledge base uses another auth type', () => {
  const config = resolveConfig(undefined, {
    DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([
      { ...PLATFORM_ENTRY, auth_type: 'API_KEY' },
    ]),
  })

  const result = checkReady(config)
  assert.equal(result.ok, false)
  assert.match(result.reason, /auth type/)
})

test('checkReady accepts the IAM auth type in any case', () => {
  const config = resolveConfig(undefined, {
    DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([{ ...PLATFORM_ENTRY, auth_type: 'iam' }]),
  })

  assert.equal(checkReady(config).ok, true)
})

// ── Region ──

test('parseKnowledgeBase accepts the auth type in any case', () => {
  assert.equal(parseKnowledgeBase({ ...PLATFORM_ENTRY, auth_type: 'iam' }).authType, 'IAM')
  assert.equal(parseKnowledgeBase({ ...PLATFORM_ENTRY, auth_type: 'Iam' }).authType, 'IAM')
})

test('regionFromEndpoint reads the region from the endpoint host', () => {
  assert.equal(regionFromEndpoint('https://agentarts.cn-north-4.myhuaweicloud.com'), 'cn-north-4')
  assert.equal(regionFromEndpoint('agentarts.ap-southeast-1.myhuaweicloud.com'), 'ap-southeast-1')
  assert.equal(regionFromEndpoint('https://kb.internal.example.com'), '')
  assert.equal(regionFromEndpoint(''), '')
})

test('resolveConfig takes the region from the endpoint host', () => {
  const config = resolveConfig({ knowledgeBases: [PLATFORM_ENTRY] }, {})

  assert.equal(config.knowledgeBases[0].region, 'cn-north-4')
})

test('the endpoint host wins over the region variable', () => {
  const config = resolveConfig({ knowledgeBases: [PLATFORM_ENTRY] }, { HUAWEICLOUD_SDK_REGION: 'cn-south-1' })

  assert.equal(config.knowledgeBases[0].region, 'cn-north-4')
})

test('a region injected for the memory base does not mis-sign the knowledge base', () => {
  // Enabling the memory base makes the Adapter inject HUAWEICLOUD_SDK_REGION
  // (default cn-southwest-2) even when the deployment exports none, and forward
  // the platform list as DSH_KNOWLEDGE_BASE_CONFIG. The knowledge base still
  // signs for its own endpoint region, not the memory default.
  const config = resolveConfig({}, {
    HUAWEICLOUD_SDK_REGION: 'cn-southwest-2',
    DSH_KNOWLEDGE_BASE_CONFIG: JSON.stringify([PLATFORM_ENTRY]),
  })

  assert.equal(config.knowledgeBases[0].region, 'cn-north-4')
})

test('the region variable applies when the endpoint names no region', () => {
  const config = resolveConfig(
    { knowledgeBases: [{ id: 'kb-1', endpoint: 'https://kb.internal.example.com' }] },
    { HUAWEICLOUD_SDK_REGION: 'cn-south-1' },
  )

  assert.equal(config.knowledgeBases[0].region, 'cn-south-1')
})

test('other region variables are not read', () => {
  const config = resolveConfig(
    { knowledgeBases: [{ id: 'kb-1', endpoint: 'https://kb.internal.example.com' }] },
    { HUAWEICLOUD_REGION: 'cn-south-1', OS_REGION_NAME: 'cn-east-2' },
  )

  assert.equal(config.knowledgeBases[0].region, '')
})
test('checkReady reports when a knowledge base has no region', () => {
  const config = resolveConfig(
    { knowledgeBases: [{ id: 'kb-1', endpoint: 'https://kb.internal.example.com' }] },
    {},
  )

  const result = checkReady(config)
  assert.equal(result.ok, false)
  assert.match(result.reason, /region/)
  assert.match(result.reason, /V11-HMAC-SHA256/)
})
