import { existsSync } from 'node:fs'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'

interface SyncRecord {
  readonly path: string
  readonly sessionDirExisted: boolean
}

const syncRecords: SyncRecord[] = []
let trackedSessionDir = ''

vi.mock('node:fs/promises', async (importOriginal) => {
  const actual = await importOriginal<typeof import('node:fs/promises')>()
  return {
    ...actual,
    async open(
      filePath: Parameters<typeof actual.open>[0],
      flags?: Parameters<typeof actual.open>[1],
      mode?: Parameters<typeof actual.open>[2],
    ) {
      const handle = await actual.open(filePath, flags, mode)
      const origSync = handle.sync.bind(handle)
      handle.sync = async () => {
        if (typeof filePath === 'string') {
          syncRecords.push({
            path: filePath,
            sessionDirExisted: trackedSessionDir.length > 0 && existsSync(trackedSessionDir),
          })
        }
        return origSync()
      }
      return handle
    },
  }
})

import { Context } from '@deepseek-ai/cordis'
import { brandString } from '@deepseek-ai/dsh-brand'
import { SESSION_FORMAT_VERSION, SessionSeq, type SessionId } from '@deepseek-ai/dsh-session'
import * as CloudPersistence from '../src/index.js'

describe('@agentarts/dsh-agentarts-session-persistence-jsonl durability', () => {
  const roots: string[] = []
  afterEach(async () => {
    syncRecords.length = 0
    trackedSessionDir = ''
    for (const root of roots.splice(0)) {
      await rm(root, { recursive: true, force: true })
    }
  })

  it('fsyncs the parent project directory after creating each new session directory', async () => {
    if (process.platform === 'win32') return
    const root = await mkdtemp(join(tmpdir(), 'dsh-cloud-persist-dur-'))
    roots.push(root)

    const ctx = new Context()
    await ctx.plugin(CloudPersistence, {
      root,
      compression: 'zstd',
      cacheSyncedParentDirs: true,
      reuseAppendFd: true,
    })

    // First session creates root, project, and session-1 dirs.
    const id1 = brandString<SessionId>('durable-sess-1')
    const h1 = await ctx.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id: id1,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })
    await h1.append([{ type: 'turn/start', seq: SessionSeq(0), time: 1000, data: { turn: 1 } }])
    await h1.flush()

    const stat1 = await ctx.sessionPersistence.stat(id1)
    expect(stat1?.location?.path).toBeDefined()
    const sess1Dir = dirname(stat1!.location!.path)
    const projectDir = dirname(sess1Dir)

    // Verify projectDir was synced after sess1Dir itself was synced.
    const sess1SyncIdx = syncRecords.findIndex(r => r.path === sess1Dir)
    const projAfterSess1Idx = syncRecords.findIndex((r, i) => i > sess1SyncIdx && r.path === projectDir)
    expect(sess1SyncIdx).toBeGreaterThanOrEqual(0)
    expect(projAfterSess1Idx).toBeGreaterThan(sess1SyncIdx)

    // Second session in the SAME project dir with cacheSyncedParentDirs=true
    // must STILL fsync projectDir AFTER sess2Dir exists on disk.
    syncRecords.length = 0
    const id2 = brandString<SessionId>('durable-sess-2')
    const expectedSess2Dir = join(projectDir, 'durable-sess-2')
    trackedSessionDir = expectedSess2Dir

    const h2 = await ctx.sessionPersistence.create({
      version: SESSION_FORMAT_VERSION,
      id: id2,
      createdAt: Date.now(),
      cwd: root,
      isSeeded: false,
      delegationDepth: 0,
    })
    await h2.flush()

    const sess2SyncIdx = syncRecords.findIndex(r => r.path === expectedSess2Dir)
    const projSyncAfterSess2 = syncRecords.find((r, i) => i > sess2SyncIdx && r.path === projectDir)
    expect(sess2SyncIdx).toBeGreaterThanOrEqual(0)
    expect(projSyncAfterSess2).toBeDefined()
    expect(projSyncAfterSess2?.sessionDirExisted).toBe(true)

    await h1.close()
    await h2.close()
    await ctx.fiber.dispose()
  })
})
