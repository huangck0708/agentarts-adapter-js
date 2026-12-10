/**
 * Tests for the logger module.
 *
 * createLogger delegates to ctx.logger when available and falls back to
 * console.warn for warnings. Info messages are suppressed when no host
 * logger is present.
 */

import test from 'node:test'
import assert from 'node:assert/strict'

import { createLogger } from '../src/log.js'

test('the host logger receives the messages', () => {
  const calls = []
  const logger = createLogger({ logger: { info: (m) => calls.push(['info', m]), warn: (m) => calls.push(['warn', m]) } }, 'kb')

  logger.info('hello')
  logger.warn('careful')

  assert.deepEqual(calls, [['info', 'hello'], ['warn', 'careful']])
})

test('without a host logger only warnings reach the console', () => {
  const written = []
  const original = console.warn
  console.warn = (message) => written.push(message)
  try {
    const logger = createLogger({}, 'kb')

    logger.info('quiet')
    logger.warn('loud')

    assert.deepEqual(written, ['[kb] loud'])
  } finally {
    console.warn = original
  }
})

test('edge cases fall back to the console', () => {
  const written = []
  const original = console.warn
  console.warn = (message) => written.push(message)
  try {
    createLogger(null, 'kb').warn('no ctx')
    createLogger({ logger: {} }, 'kb').warn('no method')
    createLogger({}, 'kb').warn(42)

    assert.deepEqual(written, ['[kb] no ctx', '[kb] no method', '[kb] 42'])
  } finally {
    console.warn = original
  }
})
