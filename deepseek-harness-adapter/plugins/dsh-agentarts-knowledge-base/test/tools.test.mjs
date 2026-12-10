/**
 * Tests for applyTools, tool execute, and renderSearchResult.
 *
 * The tool's `render` function is not exported, so we test it indirectly
 * through the registered tool definition's `output.render`.
 */

import test from 'node:test'
import assert from 'node:assert/strict'
import { applyTools, TOOL_NAME } from '../src/tools.js'
import { GatewayError } from '../src/gateway.js'

// ── Helpers ──

function createMockCtx() {
  const registered = []
  const effects = []
  return {
    registered,
    effects,
    tools: {
      register(def) {
        registered.push(def)
        return () => {
          const idx = registered.indexOf(def)
          if (idx !== -1) registered.splice(idx, 1)
        }
      },
    },
    effect(fn, label) {
      const dispose = fn()
      effects.push({ label, dispose: typeof dispose === 'function' ? dispose : () => {} })
    },
  }
}

const KNOWLEDGE_BASE = {
  id: '123',
  name: '旅游指导手册',
  authType: 'IAM',
  endpoint: 'https://agentarts.example',
  defaults: { topK: 5, minScore: 0.5, rerank: false },
}

const SECOND_KNOWLEDGE_BASE = {
  ...KNOWLEDGE_BASE,
  id: '456',
  name: '员工手册',
  defaults: { topK: 20, minScore: 0.8, rerank: true },
}

function gatewayStub(search, knowledgeBase = KNOWLEDGE_BASE) {
  return {
    knowledgeBase,
    search: search ?? (() => Promise.resolve({ total: 0, search_result_list: [] })),
  }
}

function gatewaysOf(...gateways) {
  return new Map(gateways.map(gateway => [gateway.knowledgeBase.id, gateway]))
}

// ── applyTools ──

test('applyTools registers a single tool for all knowledge bases', () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub(), gatewayStub(undefined, SECOND_KNOWLEDGE_BASE)),
    [KNOWLEDGE_BASE, SECOND_KNOWLEDGE_BASE])

  assert.equal(ctx.registered.length, 1)
  assert.equal(ctx.registered[0].name, TOOL_NAME)
  assert.deepEqual(ctx.registered[0].parameters.properties.knowledge_base.enum, ['123', '456'])
})

test('applyTools wraps registration in ctx.effect for cleanup', () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])

  assert.equal(ctx.effects.length, 1)
  assert.match(ctx.effects[0].label, /knowledge base/)

  // Disposing the effect unregisters the tool
  ctx.effects[0].dispose()
  assert.equal(ctx.registered.length, 0)
})

test('registered tool has correct parameter schema', () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])

  const tool = ctx.registered[0]
  assert.equal(tool.parameters.type, 'object')
  assert.deepEqual(tool.parameters.required, ['query', 'knowledge_base'])
  assert.ok(tool.parameters.properties.knowledge_base)
  assert.ok(tool.parameters.properties.query)
  assert.ok(tool.parameters.properties.top_k)
  assert.ok(tool.parameters.properties.min_score)
  assert.ok(tool.parameters.properties.rerank)
  assert.equal(tool.parameters.properties.knowledge_base.type, 'string')
  assert.equal(tool.parameters.properties.query.type, 'string')
  assert.equal(tool.parameters.properties.top_k.type, 'integer')
  assert.equal(tool.parameters.properties.min_score.type, 'number')
  assert.equal(tool.parameters.properties.rerank.type, 'boolean')
})

test('the parameter descriptions point at the configured default', () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])

  const tool = ctx.registered[0]
  assert.match(tool.parameters.properties.top_k.description, /默认值/)
  assert.match(tool.parameters.properties.min_score.description, /默认值/)
  assert.match(tool.parameters.properties.rerank.description, /默认值/)
})

// ── tool.execute ──

test('execute: rejects empty query', async () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await assert.rejects(
    () => tool.execute({ query: '', knowledge_base: '123' }),
    /query must not be empty/,
  )
  await assert.rejects(
    () => tool.execute({ knowledge_base: '123' }),
    /query must not be empty/,
  )
  await assert.rejects(
    () => tool.execute({ query: '   ', knowledge_base: '123' }),
    /query must not be empty/,
  )
})

test('execute: rejects a query longer than the search API accepts', async () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await assert.rejects(
    () => tool.execute({ query: 'x'.repeat(2049), knowledge_base: '123' }),
    /query must be at most 2048 characters/,
  )
})

test('execute: rejects a knowledge base that is not configured', async () => {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await assert.rejects(
    () => tool.execute({ query: 'q', knowledge_base: '999' }),
    /unknown knowledge base "999"/,
  )
  await assert.rejects(
    () => tool.execute({ query: 'q' }),
    /unknown knowledge base/,
  )
})

test('execute: searches the knowledge base the model named', async () => {
  const calls = []
  const first = gatewayStub((query, opts) => {
    calls.push({ which: 'first', query, opts })
    return Promise.resolve({ total: 0, search_result_list: [] })
  })
  const second = gatewayStub((query, opts) => {
    calls.push({ which: 'second', query, opts })
    return Promise.resolve({ total: 0, search_result_list: [] })
  }, SECOND_KNOWLEDGE_BASE)

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(first, second), [KNOWLEDGE_BASE, SECOND_KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await tool.execute({ query: '报销流程', knowledge_base: '456' }, {})
  assert.equal(calls.length, 1)
  assert.equal(calls[0].which, 'second')
})

test('execute: passes query and the knowledge base defaults to gateway.search', async () => {
  const calls = []
  const gateway = gatewayStub((query, opts) => {
    calls.push({ query, opts })
    return Promise.resolve({ total: 0, search_result_list: [] })
  })

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  const result = await tool.execute({ query: '报销流程', knowledge_base: '123' }, {})
  assert.equal(calls.length, 1)
  assert.equal(calls[0].query, '报销流程')
  assert.equal(calls[0].opts.topK, 5)
  assert.equal(calls[0].opts.minScore, 0.5)
  assert.equal(calls[0].opts.rerank, false)
  assert.equal(result.total, 0)
})

test('execute: applies the defaults of the selected knowledge base', async () => {
  const calls = []
  const gateway = gatewayStub((query, opts) => {
    calls.push(opts)
    return Promise.resolve({ total: 0, search_result_list: [] })
  }, SECOND_KNOWLEDGE_BASE)

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub(), gateway),
    [KNOWLEDGE_BASE, SECOND_KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await tool.execute({ query: 'q', knowledge_base: '456' }, {})
  assert.equal(calls[0].topK, 20)
  assert.equal(calls[0].minScore, 0.8)
  assert.equal(calls[0].rerank, true)
})

test('execute: overrides defaults with explicit args', async () => {
  const calls = []
  const gateway = gatewayStub((query, opts) => {
    calls.push({ query, opts })
    return Promise.resolve({ total: 1, search_result_list: [{ title: 't' }] })
  })

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await tool.execute({ query: 'q', knowledge_base: '123', top_k: 20, min_score: 0.9, rerank: true }, {})
  assert.equal(calls[0].opts.topK, 20)
  assert.equal(calls[0].opts.minScore, 0.9)
  assert.equal(calls[0].opts.rerank, true)
})

test('execute: clamps top_k and min_score into the range the search API accepts', async () => {
  const calls = []
  const gateway = gatewayStub((query, opts) => {
    calls.push({ query, opts })
    return Promise.resolve({ total: 0, search_result_list: [] })
  })

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await tool.execute({ query: 'q', knowledge_base: '123', top_k: 5000, min_score: 5 }, {})
  assert.equal(calls[0].opts.topK, 1000)
  assert.equal(calls[0].opts.minScore, 1)

  await tool.execute({ query: 'q', knowledge_base: '123', top_k: 0, min_score: -1 }, {})
  assert.equal(calls[1].opts.topK, 1)
  assert.equal(calls[1].opts.minScore, 0)
})

test('execute: passes exec.signal to gateway', async () => {
  const calls = []
  const gateway = gatewayStub((query, opts) => {
    calls.push(opts)
    return Promise.resolve({ total: 0, search_result_list: [] })
  })

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  const controller = new AbortController()
  await tool.execute({ query: 'q', knowledge_base: '123' }, { signal: controller.signal })
  assert.equal(calls[0].signal, controller.signal)
})

test('execute: a gateway failure reaches the model with its detail', async () => {
  const gateway = gatewayStub(() => {
    throw new GatewayError('auth', 'knowledge base search requires credentials via agentarts-sdk createCredential()')
  })

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  await assert.rejects(
    () => tool.execute({ query: 'q', knowledge_base: '123' }, {}),
    (err) => {
      assert.match(err.message, /requires credentials/)
      return true
    },
  )
})

test('execute: a cancelled search fails with the caller\'s own reason', async () => {
  const reason = new Error('stopped by the user')
  // The search stays in flight until it is cancelled.
  const gateway = gatewayStub((_query, opts) => new Promise((_resolve, reject) => {
    opts.signal.addEventListener('abort', () => reject(opts.signal.reason), { once: true })
  }))

  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gateway), [KNOWLEDGE_BASE])
  const tool = ctx.registered[0]

  const controller = new AbortController()
  const pending = tool.execute({ query: 'q', knowledge_base: '123' }, { signal: controller.signal })
  controller.abort(reason)
  // The harness records the call as cancelled by recognizing this reason.
  await assert.rejects(() => pending, (err) => err === reason)
})

// ── render ──

function render(value) {
  const ctx = createMockCtx()
  applyTools(ctx, gatewaysOf(gatewayStub()), [KNOWLEDGE_BASE])
  return ctx.registered[0].output.render({}, value)
}

test('render: empty result list shows "未找到" message', () => {
  const blocks = render({ total: 0, search_result_list: [] })
  assert.equal(blocks.length, 1)
  assert.match(blocks[0].text, /未找到/)
})

test('render: null/undefined value shows "未找到" message', () => {
  assert.match(render(null)[0].text, /未找到/)
  assert.match(render(undefined)[0].text, /未找到/)
})

test('render: single result includes title, score, and chunk_text', () => {
  const blocks = render({
    total: 1,
    search_result_list: [{ doc_id: 'd1', chunk_id: 'c1', title: '标题', chunk_text: '正文', score: 0.95 }],
  })
  assert.match(blocks[0].text, /标题/)
  assert.match(blocks[0].text, /0\.9500/)
  assert.match(blocks[0].text, /正文/)
})

test('render: multiple results separated by ---', () => {
  const blocks = render({
    total: 2,
    search_result_list: [
      { doc_id: 'd1', title: 'A', chunk_text: 'a', score: 0.9 },
      { doc_id: 'd2', title: 'B', chunk_text: 'b', score: 0.8 },
    ],
  })
  assert.match(blocks[0].text, /---/)
  assert.match(blocks[0].text, /A/)
  assert.match(blocks[0].text, /B/)
})

test('render: includes optional fields (category, tags, doc_type, subtitle, update_date_time)', () => {
  const blocks = render({
    total: 1,
    search_result_list: [{
      doc_id: 'd1',
      title: 'T',
      chunk_text: 'c',
      score: 0.5,
      category: '财务制度',
      tags: ['报销', '流程'],
      doc_type: 'doc',
      subtitle: '副标题',
      update_date_time: '2026-01-15T08:30:00Z',
    }],
  })
  assert.match(blocks[0].text, /财务制度/)
  assert.match(blocks[0].text, /报销, 流程/)
  assert.match(blocks[0].text, /doc/)
  assert.match(blocks[0].text, /副标题/)
  assert.match(blocks[0].text, /2026-01-15T08:30:00Z/)
})

test('render: falls back to "无标题" and "（空内容）" for missing title/chunk_text', () => {
  const blocks = render({ total: 1, search_result_list: [{ doc_id: 'd1', score: 0.5 }] })
  assert.match(blocks[0].text, /无标题/)
  assert.match(blocks[0].text, /（空内容）/)
})
