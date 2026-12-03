import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'
import { Context } from '@deepseek-ai/cordis'
import { brandString } from '@deepseek-ai/dsh-brand'
import { SESSION_FORMAT_VERSION, SessionSeq, type SessionEvent, type SessionHeader, type SessionId } from '@deepseek-ai/dsh-session'
import {
  SessionAlreadyExistsError,
  SessionHandleClosedError,
  SessionPersistenceNotFoundError,
} from '@deepseek-ai/dsh-session-persistence'
import * as JsonlPersistence from '@deepseek-ai/dsh-session-persistence-jsonl'
import * as CloudPersistence from '../src/index.js'

describe('@agentarts/dsh-agentarts-session-persistence-jsonl', () => {
  const roots: string[] = []
  afterEach(async () => {
    for (const root of roots.splice(0)) {
      await rm(root, { recursive: true, force: true })
    }
  })

  it('writes v4 Zstd logs readable by standard session-persistence-jsonl across processes', async () => {
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-'))
    roots.push(root)

    const ctx = new Context()
    await ctx.plugin(CloudPersistence, {
      root,
      compression: 'zstd',
      cacheSyncedParentDirs: true,
      reuseAppendFd: true,
    })

    const id = brandString<SessionId>('cloud-sess-1')
    const handle = await ctx.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })

    const ev0 = { type: 'turn/start', seq: SessionSeq(0), time: 1000, data: { turn: 1 } } as SessionEvent
    const ev1 = { type: 'step/start', seq: SessionSeq(1), time: 1005, data: { turn: 1, step: 1 } } as SessionEvent
    const ev2 = { type: 'step/end', seq: SessionSeq(2), time: 1020, data: { turn: 1, step: 1 } } as SessionEvent

    await handle.append([ev0])
    await handle.append([ev1, ev2])
    await handle.flush()
    await handle.close()
    await ctx.fiber.dispose()

    // Reopen using standard upstream session-persistence-jsonl to verify 100% physical compatibility.
    const readerCtx = new Context()
    await readerCtx.plugin(JsonlPersistence, { root, compression: 'zstd' })
    const readHandle = await readerCtx.sessionPersistence.open(id, 'read')
    const { events } = await readHandle.read()
    expect(events.map(e => e.type)).toEqual(['turn/start', 'step/start', 'step/end'])
    expect(events.map(e => e.seq)).toEqual([SessionSeq(0), SessionSeq(1), SessionSeq(2)])
    await readHandle.close()
    await readerCtx.fiber.dispose()
  })

  it('supports concurrent session creations sharing parent directories without contention errors', async () => {
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-conc-'))
    roots.push(root)

    const ctx = new Context()
    await ctx.plugin(CloudPersistence, { root, compression: 'zstd', cacheSyncedParentDirs: true, reuseAppendFd: true })

    const handles = await Promise.all(Array.from({ length: 8 }, async (_, idx) => {
      const id = brandString<SessionId>(`conc-sess-${idx}`)
      const h = await ctx.sessionPersistence.create({
        version: SESSION_FORMAT_VERSION,
        id,
        createdAt: Date.now(),
        cwd: root,
        isSeeded: false,
        delegationDepth: 0,
      })
      await h.append([{ type: 'turn/start', seq: SessionSeq(0), time: 1000 + idx, data: { turn: 1 } }])
      return h
    }))

    await Promise.all(handles.map(h => h.close()))
    const listed = await ctx.sessionPersistence.list()
    expect(listed).toHaveLength(8)
    await ctx.fiber.dispose()
  })

  it('routes live session/event and session/flush for both newly created and resumed write handles', async () => {
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-live-'))
    roots.push(root)

    const ctx1 = new Context()
    await ctx1.plugin(CloudPersistence, { root, compression: 'zstd', cacheSyncedParentDirs: true, reuseAppendFd: true })
    const id = brandString<SessionId>('live-sess-1')
    const h1 = await ctx1.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })
    const fakeSession = { id } as never
    ctx1.emit('session/event', fakeSession, Object.freeze({ type: 'turn/start', seq: SessionSeq(0), time: 1000, data: { turn: 1 } } as SessionEvent))
    await ctx1.parallel('session/flush', fakeSession)
    await h1.close()
    await ctx1.fiber.dispose()

    // Resume via CloudPersistence in a fresh Context and emit live event #1
    const ctx2 = new Context()
    await ctx2.plugin(CloudPersistence, { root, compression: 'zstd', cacheSyncedParentDirs: true, reuseAppendFd: true })
    const h2 = await ctx2.sessionPersistence.open(id, 'write')
    const before = await h2.read()
    expect(before.events.map(e => e.seq)).toEqual([SessionSeq(0)])

    ctx2.emit('session/event', fakeSession, Object.freeze({ type: 'step/start', seq: SessionSeq(1), time: 1010, data: { turn: 1, step: 1 } } as SessionEvent))
    await ctx2.parallel('session/flush', fakeSession)
    await h2.close()
    await ctx2.fiber.dispose()

    // Verify full log via standard session-persistence-jsonl
    const readerCtx = new Context()
    await readerCtx.plugin(JsonlPersistence, { root, compression: 'zstd' })
    const r = await readerCtx.sessionPersistence.open(id, 'read')
    const after = await r.read()
    expect(after.events.map(e => e.type)).toEqual(['turn/start', 'step/start'])
    expect(after.events.map(e => e.seq)).toEqual([SessionSeq(0), SessionSeq(1)])
    await r.close()
    await readerCtx.fiber.dispose()
  })

  it('rejects concurrent create() calls for the same session id atomically', async () => {
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-dup-'))
    roots.push(root)

    const ctx = new Context()
    await ctx.plugin(CloudPersistence, { root, compression: 'zstd', cacheSyncedParentDirs: true, reuseAppendFd: true })

    const id = brandString<SessionId>('race-same-id')
    const header: SessionHeader = {
      version: SESSION_FORMAT_VERSION,
      id,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    }

    const results = await Promise.allSettled([
      ctx.sessionPersistence.create(header),
      ctx.sessionPersistence.create(header),
      ctx.sessionPersistence.create(header),
    ])

    const fulfilled = results.filter(r => r.status === 'fulfilled')
    const rejected = results.filter(r => r.status === 'rejected')
    expect(fulfilled).toHaveLength(1)
    expect(rejected).toHaveLength(2)
    for (const r of rejected) {
      expect(r.reason).toBeInstanceOf(SessionAlreadyExistsError)
    }

    // Verify the single winning handle owns live routing and writes cleanly.
    const winner = fulfilled[0]!.value
    const fakeSession = { id } as never
    ctx.emit('session/event', fakeSession, Object.freeze({ type: 'turn/start', seq: SessionSeq(0), time: 1000, data: { turn: 1 } } as SessionEvent))
    await ctx.parallel('session/flush', fakeSession)
    const snap = await winner.read()
    expect(snap.events.map(e => e.seq)).toEqual([SessionSeq(0)])
    await winner.close()
    await ctx.fiber.dispose()
  })

  it('preserves cross-handle read freshness when a read handle is opened before materialization', async () => {
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-read-fresh-'))
    roots.push(root)

    const ctx = new Context()
    await ctx.plugin(CloudPersistence, { root, compression: 'zstd', cacheSyncedParentDirs: true, reuseAppendFd: true })

    const id = brandString<SessionId>('fresh-read-sess')
    const writer = await ctx.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })

    // Open read handle BEFORE writer has materialized anything on disk.
    const reader = await ctx.sessionPersistence.open(id, 'read')
    expect((await reader.read()).events).toEqual([])

    const ev0: SessionEvent = { type: 'turn/start', seq: SessionSeq(0), time: 1000, data: { turn: 1 } }
    const ev1: SessionEvent = { type: 'step/start', seq: SessionSeq(1), time: 1010, data: { turn: 1, step: 1 } }
    const ev2: SessionEvent = { type: 'step/end', seq: SessionSeq(2), time: 1020, data: { turn: 1, step: 1 } }

    await writer.append([ev0, ev1])
    await writer.flush()

    // Previously opened read handle must now observe the newly persisted prefix.
    const firstRead = await reader.read()
    expect(firstRead.events.map(e => e.seq)).toEqual([SessionSeq(0), SessionSeq(1)])

    await writer.append([ev2])
    const sliced = await reader.read(1, 2)
    expect(sliced.events.map(e => e.seq)).toEqual([SessionSeq(1), SessionSeq(2)])

    await writer.close()
    // Read handle stays usable after writer closes.
    const afterClose = await reader.read()
    expect(afterClose.events.map(e => e.seq)).toEqual([SessionSeq(0), SessionSeq(1), SessionSeq(2)])

    await reader.close()
    await expect(reader.read()).rejects.toBeInstanceOf(SessionHandleClosedError)

    // Unmaterialized session closed without persisting reports NotFound on subsequent read.
    const ghostId = brandString<SessionId>('ghost-unmaterialized')
    const ghostWriter = await ctx.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id: ghostId,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })
    const ghostReader = await ctx.sessionPersistence.open(ghostId, 'read')
    expect((await ghostReader.read()).events).toEqual([])
    await ghostWriter.close()
    await expect(ghostReader.read()).rejects.toBeInstanceOf(SessionPersistenceNotFoundError)
    await ghostReader.close()

    await ctx.fiber.dispose()
  })
})
