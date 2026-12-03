/**
 * Cloud-optimized JSONL/Zstd `SessionPersistence` backend implementing the
 * `ctx.sessionPersistence` capability seam with 100% physical compatibility
 * with `session.v4.jsonl[.zstd]`.
 *
 * Optimizations over the default JSONL backend on the hot write path:
 * 1. `cacheSyncedParentDirs`: remembers process-synced `root` and `project`
 *    parent directories so concurrent session materializations sync only their
 *    own per-session directory (1 dir fsync instead of 4), eliminating shared
 *    parent inode lock contention under C=4/C=8 concurrency.
 * 2. `reuseAppendFd`: keeps one open append `FileHandle` per active write
 *    lease, eliminating per-flush `open()/stat()/close()` syscalls while
 *    preserving atomic truncate+fsync rollback on write failure.
 * 3. Direct frozen-event buffering without redundant double `structuredClone`.
 *
 * All cold reads, `open()`, `stat()`, `list()`, historical v0->v4 migrations,
 * and seeded forks delegate to an isolated `JsonlSessionPersistence` instance
 * after draining active in-process cloud writers for strict freshness.
 *
 * @module @agentarts/dsh-agentarts-session-persistence-jsonl
 */

import { Context, type Fiber } from '@deepseek-ai/cordis'
import z from '@deepseek-ai/schemastery'
import { randomBytes } from 'node:crypto'
import { link, mkdir, open, rm, stat } from 'node:fs/promises'
import type { FileHandle } from 'node:fs/promises'
import { dirname, join, resolve } from 'node:path'
import { promisify } from 'node:util'
import { constants, zstdCompress, type ZstdOptions } from 'node:zlib'
import { brandString } from '@deepseek-ai/dsh-brand'
import {
  SESSION_FORMAT_VERSION,
  SessionLogOffset,
  type Session,
  type SessionEvent,
  type SessionHeader,
  type SessionId,
  type SessionLogOffset as SessionLogOffsetType,
} from '@deepseek-ai/dsh-session'
import { sessionFormatLogFilename, type SessionFormatEvent } from '@deepseek-ai/dsh-session-format'
import { sessionFormatCatalog } from '@deepseek-ai/dsh-session-format-catalog'
import {
  assertContiguous,
  materializeAppendBatch,
  materializeCreateHeader,
  SessionAlreadyExistsError,
  SessionAlreadyOwnedError,
  SessionHandleClosedError,
  SessionPersistence,
  SessionReadOnlyError,
  type SessionAccess,
  type SessionHandle,
  type SessionHandleAppendOptions,
  type SessionHandleFlushOptions,
  type SessionHandleReadOptions,
  type SessionHandleReadResult,
  type SessionPersistenceCreateOptions,
  type SessionPersistenceListOptions,
  type SessionPersistenceOpenOptions,
  type SessionPersistenceRevision,
  type SessionPersistenceSnapshot,
  type SessionPersistenceStatOptions,
} from '@deepseek-ai/dsh-session-persistence'
import * as JsonlPersistencePlugin from '@deepseek-ai/dsh-session-persistence-jsonl'
import {
  JsonlCompressionSchema,
  type JsonlCompression,
} from '@deepseek-ai/dsh-session-persistence-jsonl'
import { tryLockExclusive } from '@deepseek-ai/node-addon-system/flock'

/** Cordis plugin name used by Loader diagnostics. */
export const name = 'dsh-agentarts-session-persistence-jsonl'

const LIVE_WRITE_BATCH_MAX_DELAY_MS = 200
const LEASE_FILENAME = 'session.lock'
const zstdCompressAsync = promisify(zstdCompress)
const ZSTD_CHECKSUM_OPTIONS: ZstdOptions = {
  params: { [constants.ZSTD_c_checksumFlag]: 1 },
}

/** Validated deployment configuration for {@link apply}. */
export interface Config {
  /** Root directory for all session files. Required. */
  root: string
  /** Physical encoding; defaults to checksummed Zstandard frames. */
  compression?: JsonlCompression
  /** Maximum concurrent directory/header reads in `list()`. */
  listConcurrency?: number
  /** Cache already-fsynced `root` and `project` parent directories within this process. */
  cacheSyncedParentDirs?: boolean
  /** Keep an open append FileHandle per materialized session while holding its write lease. */
  reuseAppendFd?: boolean
}

/** Loader schema validating all persistence tunables. */
export const Config: z<Config> = z.object({
  root: z.string().required(),
  compression: JsonlCompressionSchema,
  listConcurrency: z.natural().min(1).default(3),
  cacheSyncedParentDirs: z.boolean().default(true),
  reuseAppendFd: z.boolean().default(true),
})

/** Encode an arbitrary segment injectively, matching `session-persistence-jsonl/format.ts`. */
function encodeSegment(raw: string): string {
  if (raw.length === 0) throw new Error('cannot encode an empty path segment')
  if (raw === '.') return '~002E'
  if (raw === '..') return '~002E~002E'
  let out = ''
  for (let i = 0; i < raw.length; i++) {
    const code = raw.charCodeAt(i)
    const ch = String.fromCharCode(code)
    if (ch !== '~' && /^[A-Za-z0-9._-]$/.test(ch)) {
      out += ch
    } else {
      out += '~' + code.toString(16).toUpperCase().padStart(4, '0')
    }
  }
  return out
}

/** Build the readable project directory key, matching `session-persistence-jsonl/format.ts`. */
function projectKey(cwd: string): string {
  if (cwd.length === 0) throw new Error('cannot encode an empty project path')
  let readable = ''
  let separatorRun = false
  for (let i = 0; i < cwd.length; i++) {
    const code = cwd.charCodeAt(i)
    const ch = String.fromCharCode(code)
    if (ch === '/' || ch === '\\' || ch === ':') {
      if (!separatorRun) readable += '-'
      separatorRun = true
    } else if (ch !== '~' && /^[A-Za-z0-9._-]$/.test(ch)) {
      readable += ch
      separatorRun = false
    } else {
      readable += '~' + code.toString(16).toUpperCase().padStart(4, '0')
      separatorRun = false
    }
  }
  const slug = readable.replace(/^-+/, '') || 'root'
  return `--${slug.slice(0, 251)}--`
}

function projectDir(root: string, cwd: string | undefined): string {
  return cwd === undefined ? join(root, '_no-cwd') : join(root, projectKey(cwd))
}

function sessionDir(root: string, cwd: string | undefined, id: SessionId): string {
  return join(projectDir(root, cwd), encodeSegment(id))
}

function currentLogPath(root: string, cwd: string | undefined, id: SessionId, compression: JsonlCompression): string {
  const suffix = compression === 'zstd' ? '.zstd' : ''
  return join(sessionDir(root, cwd, id), `${sessionFormatLogFilename(SESSION_FORMAT_VERSION)}${suffix}`)
}

function isLockContention(error: unknown): boolean {
  const code = (error as NodeJS.ErrnoException | null)?.code
  return code === 'EAGAIN' || code === 'EWOULDBLOCK'
}

function isENOENT(error: unknown): boolean {
  return (error as NodeJS.ErrnoException | null)?.code === 'ENOENT'
}

/** Acquire a POSIX flock lease matching `session-persistence-jsonl/lease.ts`. */
async function acquirePosixLease(dir: string, id: SessionId): Promise<FileHandle> {
  const lockPath = join(dir, LEASE_FILENAME)
  await mkdir(dir, { recursive: true, mode: 0o700 })
  for (let attempt = 0; attempt < 3; attempt += 1) {
    const handle = await open(lockPath, 'a+', 0o600)
    try {
      await tryLockExclusive(handle.fd)
      const [fdStat, pathStat] = await Promise.all([handle.stat(), stat(lockPath)])
      if (fdStat.ino === pathStat.ino && fdStat.dev === pathStat.dev) {
        return handle
      }
      await handle.close()
    } catch (error: unknown) {
      await handle.close().catch(() => {})
      if (isLockContention(error)) throw new SessionAlreadyOwnedError(id)
      throw error
    }
  }
  throw new SessionAlreadyOwnedError(id)
}

async function compressFrame(text: string): Promise<Buffer> {
  return zstdCompressAsync(Buffer.from(text, 'utf8'), ZSTD_CHECKSUM_OPTIONS)
}

function encodeEventsText(events: readonly SessionEvent[]): string {
  return events.map((event) => {
    const formatEvent: SessionFormatEvent = { ...event, data: event.data as never }
    return JSON.stringify(sessionFormatCatalog.encodeCurrentEvent(formatEvent))
  }).join('\n') + '\n'
}

function encodeHeaderText(header: SessionHeader, inheritedEventCount: SessionLogOffsetType): string {
  return JSON.stringify(sessionFormatCatalog.encodeCurrentHeader({
    ...header,
    delegationDepth: header.delegationDepth ?? 0,
  }, inheritedEventCount)) + '\n'
}

async function syncDirPosix(dir: string): Promise<void> {
  const handle = await open(dir, 'r')
  try {
    await handle.sync()
  } finally {
    await handle.close()
  }
}

/** Fast write handle with cached parent-dir fsync and lease-scoped append FD reuse. */
class CloudWriteHandle implements SessionHandle {
  readonly access: SessionAccess = 'write'
  private chain: Promise<unknown> = Promise.resolve()
  private closing: Promise<void> | undefined
  private leaseHandle: FileHandle | undefined
  private appendFd: FileHandle | undefined
  private fileSize = 0
  private cursor = 0
  private materialized = false
  private buffered: SessionEvent[] = []
  private batchTimer: ReturnType<typeof setTimeout> | undefined
  private drainPaused = false
  private draining: Promise<void> | undefined

  constructor(
    private readonly backend: CloudJsonlSessionPersistence,
    readonly id: SessionId,
    readonly header: SessionHeader,
    readonly inheritedEventCount: SessionLogOffsetType,
    readonly pendingRevision: SessionPersistenceRevision,
  ) {}

  get isMaterialized(): boolean {
    return this.materialized
  }

  async read(offset = 0, length = Number.MAX_SAFE_INTEGER, options?: SessionHandleReadOptions): Promise<SessionHandleReadResult> {
    this.assertOpen('read')
    options?.signal?.throwIfAborted()
    await this.drainLive()
    if (!this.materialized) return { eventState: 'detached', events: [] }
    const reader = await this.backend.openDelegateRead(this.id, options)
    try {
      return await reader.read(offset, length, options)
    } finally {
      await reader.close()
    }
  }

  async append(events: readonly SessionEvent[], options?: SessionHandleAppendOptions): Promise<void> {
    this.assertOpen('append')
    const batch = materializeAppendBatch(events)
    return this.run('append', async () => {
      options?.signal?.throwIfAborted()
      await this.persistContiguous(batch)
    })
  }

  async flush(options?: SessionHandleFlushOptions): Promise<void> {
    this.assertOpen('flush')
    options?.signal?.throwIfAborted()
    await this.drainLive()
    return this.run('flush', async () => {
      options?.signal?.throwIfAborted()
      if (this.materialized) return
      await this.ensureLease()
      await this.materializeOnDisk([])
      this.materialized = true
      this.backend.markMaterialized(this.id)
    })
  }

  close(): Promise<void> {
    return this.closing ??= (async () => {
      let drainFailure: unknown
      for (;;) {
        try {
          await this.drainLive()
        } catch (error: unknown) {
          drainFailure = error
          break
        }
        await this.chain
        if (this.buffered.length === 0) break
      }
      await this.chain

      const failures: Error[] = []
      if (drainFailure !== undefined) {
        failures.push(drainFailure instanceof Error ? drainFailure : new Error(typeof drainFailure === 'string' ? drainFailure : 'drain failed'))
      }
      try {
        await this.closeAppendFd()
      } catch (error: unknown) {
        failures.push(error instanceof Error ? error : new Error(String(error)))
      }
      try {
        if (this.leaseHandle !== undefined) {
          const lease = this.leaseHandle
          this.leaseHandle = undefined
          await lease.close()
        }
      } catch (error: unknown) {
        failures.push(error instanceof Error ? error : new Error(String(error)))
      }
      this.backend.releaseCloudWriter(this)
      if (failures.length > 1) throw new AggregateError(failures, `session "${this.id}": close failed`)
      if (failures[0] !== undefined) throw failures[0]
    })()
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.close()
  }

  enqueueLive(event: SessionEvent, reportBackgroundFailure: (error: unknown) => void): void {
    // Live Session.append already deep-freezes events before publishing `session/event`.
    this.buffered.push(Object.isFrozen(event) ? event : structuredClone(event))
    if (this.batchTimer !== undefined || this.drainPaused) return
    this.batchTimer = setTimeout(() => {
      this.batchTimer = undefined
      this.drainLive().catch(reportBackgroundFailure)
    }, LIVE_WRITE_BATCH_MAX_DELAY_MS)
    this.batchTimer.unref()
  }

  drainLive(): Promise<void> {
    return this.draining ??= this.drainBuffered().finally(() => {
      this.draining = undefined
    })
  }

  private async drainBuffered(): Promise<void> {
    if (this.batchTimer !== undefined) {
      clearTimeout(this.batchTimer)
      this.batchTimer = undefined
    }
    this.drainPaused = false
    while (this.buffered.length > 0) {
      await this.enqueueChain(async () => {
        const batch = this.buffered.splice(0)
        try {
          await this.persistContiguous(batch)
        } catch (error: unknown) {
          this.buffered = batch.concat(this.buffered)
          this.drainPaused = true
          throw error
        }
      })
    }
  }

  private async persistContiguous(batch: readonly SessionEvent[]): Promise<void> {
    if (batch.length === 0) return
    await this.ensureLease()
    assertContiguous(this.id, batch, this.cursor)
    if (!this.materialized) {
      await this.materializeOnDisk(batch)
      this.materialized = true
      this.backend.markMaterialized(this.id)
    } else {
      await this.appendOnDisk(batch)
    }
    this.cursor += batch.length
  }

  private async ensureLease(): Promise<void> {
    if (this.leaseHandle !== undefined) return
    const dir = sessionDir(this.backend.rootDir, this.header.cwd, this.id)
    await this.backend.ensureParentDirsDurable(this.header.cwd)
    this.leaseHandle = await acquirePosixLease(dir, this.id)
  }

  private async materializeOnDisk(events: readonly SessionEvent[]): Promise<void> {
    const dir = sessionDir(this.backend.rootDir, this.header.cwd, this.id)
    const finalPath = currentLogPath(this.backend.rootDir, this.header.cwd, this.id, this.backend.compressionMode)
    const headerText = encodeHeaderText(this.header, this.inheritedEventCount)
    let payload: Buffer
    if (this.backend.compressionMode === 'none') {
      payload = Buffer.from(events.length === 0 ? headerText : headerText + encodeEventsText(events), 'utf8')
    } else if (events.length === 0) {
      payload = await compressFrame(headerText)
    } else {
      const [headerFrame, eventFrame] = await Promise.all([
        compressFrame(headerText),
        compressFrame(encodeEventsText(events)),
      ])
      payload = Buffer.concat([headerFrame, eventFrame])
    }

    await this.backend.ensureParentDirsDurable(this.header.cwd)
    await mkdir(dir, { recursive: true, mode: 0o700 })

    const tmp = `${finalPath}.${randomBytes(6).toString('hex')}.tmp`
    const tmpHandle = await open(tmp, 'wx', 0o600)
    try {
      await tmpHandle.writeFile(payload)
      await tmpHandle.sync()
    } finally {
      await tmpHandle.close()
    }

    let linked = false
    try {
      await link(tmp, finalPath)
      linked = true
    } finally {
      if (!linked) await rm(tmp, { force: true })
    }
    await syncDirPosix(dir)
    await this.backend.syncProjectDirForChild(dirname(dir))
    try {
      await rm(tmp, { force: true })
    } catch (_redundantTempCleanupFailed) {
      // Log is already durably published via link() + session/project dir fsync.
    }
    this.fileSize = payload.length
  }

  private async appendOnDisk(events: readonly SessionEvent[]): Promise<void> {
    const text = encodeEventsText(events)
    const payload = this.backend.compressionMode === 'zstd'
      ? await compressFrame(text)
      : Buffer.from(text, 'utf8')
    const path = currentLogPath(this.backend.rootDir, this.header.cwd, this.id, this.backend.compressionMode)

    if (!this.backend.reuseFdEnabled) {
      const handle = await open(path, 'a')
      try {
        const { size: before } = await handle.stat()
        try {
          await handle.writeFile(payload)
          await handle.sync()
          this.fileSize = before + payload.length
        } catch (error: unknown) {
          await handle.close().catch(() => {})
          await this.rollbackTruncate(path, before)
          throw error
        }
      } finally {
        await handle.close().catch(() => {})
      }
      return
    }

    if (this.appendFd === undefined) {
      this.appendFd = await open(path, 'a')
      if (this.fileSize === 0) {
        this.fileSize = (await this.appendFd.stat()).size
      }
    }
    const before = this.fileSize
    try {
      await this.appendFd.writeFile(payload)
      await this.appendFd.sync()
      this.fileSize = before + payload.length
    } catch (error: unknown) {
      await this.closeAppendFd().catch(() => {})
      await this.rollbackTruncate(path, before)
      throw error
    }
  }

  private async rollbackTruncate(path: string, size: number): Promise<void> {
    const handle = await open(path, 'r+')
    try {
      await handle.truncate(size)
      await handle.sync()
      this.fileSize = size
    } finally {
      await handle.close()
    }
  }

  private async closeAppendFd(): Promise<void> {
    if (this.appendFd === undefined) return
    const fd = this.appendFd
    this.appendFd = undefined
    await fd.close()
  }

  private enqueueChain(op: () => Promise<void>): Promise<void> {
    const next = this.chain.then(op)
    this.chain = next.catch(() => {})
    return next
  }

  private async run(operation: string, op: () => Promise<void>): Promise<void> {
    this.assertOpen(operation)
    return this.enqueueChain(async () => {
      this.assertOpen(operation)
      return op()
    })
  }

  private assertOpen(operation: string): void {
    if (this.closing !== undefined) throw new SessionHandleClosedError(this.id, operation)
  }
}

/**
 * Read handle created while a session is still pending materialization.
 * Follows the session's live persistence state across subsequent `append()` /
 * `flush()` / `close()` transitions instead of permanently returning an empty log.
 */
class CloudReadHandle implements SessionHandle {
  readonly access: SessionAccess = 'read'
  private closed = false

  constructor(
    private readonly backend: CloudJsonlSessionPersistence,
    readonly id: SessionId,
    readonly header: SessionHeader,
    readonly inheritedEventCount: SessionLogOffsetType,
  ) {}

  async read(
    offset = 0,
    length = Number.MAX_SAFE_INTEGER,
    options?: SessionHandleReadOptions,
  ): Promise<SessionHandleReadResult> {
    if (this.closed) throw new SessionHandleClosedError(this.id, 'read')
    if (!Number.isSafeInteger(offset) || offset < 0) {
      throw new TypeError(`read offset must be a non-negative safe integer, got ${String(offset)}`)
    }
    if (!Number.isSafeInteger(length) || length < 0) {
      throw new TypeError(`read length must be a non-negative safe integer, got ${String(length)}`)
    }
    options?.signal?.throwIfAborted()

    const active = this.backend.getCloudWriter(this.id)
    if (active !== undefined) {
      await active.drainLive()
      if (!active.isMaterialized) {
        return { eventState: 'detached', events: [] }
      }
    }

    const reader = await this.backend.openDelegateRead(this.id, options)
    try {
      return await reader.read(offset, length, options)
    } finally {
      await reader.close()
    }
  }

  append(): Promise<void> {
    return Promise.reject(new SessionReadOnlyError(this.id, 'append'))
  }

  flush(): Promise<void> {
    return Promise.reject(new SessionReadOnlyError(this.id, 'flush'))
  }

  close(): Promise<void> {
    this.closed = true
    return Promise.resolve()
  }

  [Symbol.asyncDispose](): Promise<void> {
    return this.close()
  }
}

/** Double-buffered group-commit state for syncing a project directory after child creation. */
interface ProjectSyncState {
  /** Currently executing `syncDirPosix(project)`; only covers children created before it began. */
  active: Promise<void>
  /** Queued next `syncDirPosix(project)` covering children created after `active` began. */
  pending: Promise<void> | undefined
}

/**
 * Cloud-optimized JSONL/Zstd SessionPersistence provider.
 */
export class CloudJsonlSessionPersistence extends SessionPersistence {
  readonly rootDir: string
  readonly compressionMode: JsonlCompression
  readonly cacheSyncedParentDirs: boolean
  readonly reuseFdEnabled: boolean
  private readonly syncedDirs = new Set<string>()
  private readonly dirSyncInFlight = new Map<string, Promise<void>>()
  private readonly projectSyncStates = new Map<string, ProjectSyncState>()
  private readonly creatingIds = new Set<SessionId>()
  private readonly cloudWriters = new Map<SessionId, CloudWriteHandle>()
  private pendingCounter = 0

  constructor(
    ctx: Context,
    resourceCtx: Context,
    config: Config,
    private readonly delegate: SessionPersistence,
  ) {
    super(ctx)
    this.rootDir = resolve(config.root)
    this.compressionMode = config.compression ?? 'zstd'
    this.cacheSyncedParentDirs = config.cacheSyncedParentDirs ?? true
    this.reuseFdEnabled = config.reuseAppendFd ?? true

    resourceCtx.effect(function* (this: CloudJsonlSessionPersistence) {
      yield async () => {
        const errors: unknown[] = []
        for (const writer of [...this.cloudWriters.values()]) {
          try {
            await writer.close()
          } catch (error: unknown) {
            errors.push(error)
          }
        }
        if (errors.length > 0) throw new AggregateError(errors, 'dsh-agentarts-session-persistence-jsonl dispose failed')
      }
      yield ctx.on('session/event', (session: Session, event) => {
        this.cloudWriters.get(session.id)?.enqueueLive(event, (error) => {
          ctx.logger.warn(`dsh-agentarts-session-persistence-jsonl: background write for "${session.id}" failed: ${String(error)}`)
        })
      })
      yield ctx.on('session/flush', (session: Session) => {
        const writer = this.cloudWriters.get(session.id)
        if (writer === undefined) return undefined
        return (async () => {
          await writer.drainLive()
          await writer.flush()
        })()
      })
      yield ctx.on('session/disposed', (session: Session) => {
        const writer = this.cloudWriters.get(session.id)
        if (writer === undefined) return
        writer.close().catch((error: unknown) => {
          ctx.logger.warn(`dsh-agentarts-session-persistence-jsonl: final drain for "${session.id}" failed: ${String(error)}`)
        })
      })
    }.bind(this), 'dsh-agentarts-session-persistence-jsonl live routing and handles')
  }

  /** Ensure `root` and `project` directories exist and are synced once per process (singleflight). */
  async ensureParentDirsDurable(cwd: string | undefined): Promise<void> {
    const project = projectDir(this.rootDir, cwd)
    await this.ensureDirSyncedOnce(this.rootDir, dirname(this.rootDir))
    await this.ensureDirSyncedOnce(project, this.rootDir)
  }

  private async ensureDirSyncedOnce(dir: string, parentToSync: string): Promise<void> {
    if (this.cacheSyncedParentDirs && this.syncedDirs.has(dir)) return
    let task = this.dirSyncInFlight.get(dir)
    if (task === undefined) {
      task = (async () => {
        await mkdir(dir, { recursive: true, mode: 0o700 })
        if (process.platform !== 'win32') {
          try {
            await syncDirPosix(parentToSync)
          } catch (error: unknown) {
            if (!isENOENT(error)) throw error
            this.syncedDirs.delete(parentToSync)
            await mkdir(parentToSync, { recursive: true, mode: 0o700 })
            await mkdir(dir, { recursive: true, mode: 0o700 })
            await syncDirPosix(parentToSync)
          }
        }
        if (this.cacheSyncedParentDirs) this.syncedDirs.add(dir)
      })().finally(() => {
        this.dirSyncInFlight.delete(dir)
      })
      this.dirSyncInFlight.set(dir, task)
    }
    await task
  }

  /**
   * Durably fsync `project` AFTER a new child session directory has been created.
   * Uses a crash-safe double-buffered barrier: callers arriving while an fsync is
   * already in flight never share that earlier fsync (which started before their
   * `mkdir`), and instead coalesce onto a single follow-up fsync.
   */
  syncProjectDirForChild(project: string): Promise<void> {
    if (process.platform === 'win32') return Promise.resolve()
    const existing = this.projectSyncStates.get(project)
    if (existing === undefined) {
      const state: ProjectSyncState = { active: Promise.resolve(), pending: undefined }
      state.active = this.runProjectSync(project, () => {
        if (this.projectSyncStates.get(project) === state && state.pending === undefined) {
          this.projectSyncStates.delete(project)
        }
      })
      this.projectSyncStates.set(project, state)
      return state.active
    }
    if (existing.pending === undefined) {
      const prevActive = existing.active
      existing.pending = prevActive.catch(() => {}).then(() => {
        const promoted: ProjectSyncState = { active: Promise.resolve(), pending: undefined }
        promoted.active = this.runProjectSync(project, () => {
          if (this.projectSyncStates.get(project) === promoted && promoted.pending === undefined) {
            this.projectSyncStates.delete(project)
          }
        })
        this.projectSyncStates.set(project, promoted)
        return promoted.active
      })
    }
    return existing.pending
  }

  private runProjectSync(project: string, onDone: () => void): Promise<void> {
    return syncDirPosix(project).finally(onDone)
  }

  markMaterialized(_id: SessionId): void {
    // Future `stat()`/`open()` calls read from the materialized artifact on disk.
  }

  getCloudWriter(id: SessionId): CloudWriteHandle | undefined {
    return this.cloudWriters.get(id)
  }

  releaseCloudWriter(writer: CloudWriteHandle): void {
    if (this.cloudWriters.get(writer.id) === writer) {
      this.cloudWriters.delete(writer.id)
    }
  }

  openDelegateRead(id: SessionId, options?: SessionPersistenceOpenOptions): Promise<SessionHandle> {
    return this.delegate.open(id, 'read', options)
  }

  async create(header: SessionHeader, options?: SessionPersistenceCreateOptions): Promise<SessionHandle> {
    options?.signal?.throwIfAborted()
    const validatedHeader = materializeCreateHeader(header)
    const inheritedEventCount = SessionLogOffset(options?.inheritedEventCount ?? 0)
    // Fail fast on seeded/cut mismatch with the same refusal as materialization.
    encodeHeaderText(validatedHeader, inheritedEventCount)

    // Synchronously reserve the session ID before any async work so concurrent
    // creates for the same ID cannot race across `delegate.stat()`.
    if (this.cloudWriters.has(validatedHeader.id) || this.creatingIds.has(validatedHeader.id)) {
      throw new SessionAlreadyExistsError(validatedHeader.id)
    }
    this.creatingIds.add(validatedHeader.id)
    try {
      // Seeded forks & Win32 delegate directly to the full JSONL backend for identical semantics.
      if (validatedHeader.isSeeded || process.platform === 'win32') {
        return await this.delegate.create(validatedHeader, options)
      }
      const statOptions: SessionPersistenceStatOptions = options?.signal === undefined ? {} : { signal: options.signal }
      const existing = await this.delegate.stat(validatedHeader.id, statOptions)
      options?.signal?.throwIfAborted()
      if (existing !== undefined) {
        throw new SessionAlreadyExistsError(validatedHeader.id)
      }
      const revision = brandString<SessionPersistenceRevision>(`memory:dsh-agentarts-session-persistence-jsonl:${++this.pendingCounter}`)
      const handle = new CloudWriteHandle(this, validatedHeader.id, validatedHeader, inheritedEventCount, revision)
      this.cloudWriters.set(validatedHeader.id, handle)
      return handle
    } finally {
      this.creatingIds.delete(validatedHeader.id)
    }
  }

  async open(id: SessionId, access: SessionAccess, options?: SessionPersistenceOpenOptions): Promise<SessionHandle> {
    options?.signal?.throwIfAborted()
    if (access === 'write' && this.creatingIds.has(id)) {
      throw new SessionAlreadyOwnedError(id)
    }
    const active = this.cloudWriters.get(id)
    if (active !== undefined) {
      if (access === 'write') throw new SessionAlreadyOwnedError(id)
      await active.drainLive()
      if (!active.isMaterialized) {
        return new CloudReadHandle(this, id, active.header, active.inheritedEventCount)
      }
    }
    return this.delegate.open(id, access, options)
  }

  async flush(): Promise<void> {
    const errors: unknown[] = []
    for (const writer of [...this.cloudWriters.values()]) {
      try {
        await writer.drainLive()
        await writer.flush()
      } catch (error: unknown) {
        if (error instanceof SessionHandleClosedError) continue
        errors.push(error)
      }
    }
    try {
      await this.delegate.flush()
    } catch (error: unknown) {
      errors.push(error)
    }
    if (errors.length > 0) throw new AggregateError(errors, 'dsh-agentarts-session-persistence-jsonl flush failed')
  }

  async stat(id: SessionId, options?: SessionPersistenceStatOptions): Promise<SessionPersistenceSnapshot | undefined> {
    const active = this.cloudWriters.get(id)
    if (active !== undefined && !active.isMaterialized) {
      return {
        header: active.header,
        formatStatus: 'current',
        revision: active.pendingRevision,
        eventCount: 0,
      }
    }
    return this.delegate.stat(id, options)
  }

  async list(options?: SessionPersistenceListOptions): Promise<readonly SessionPersistenceSnapshot[]> {
    const stored = await this.delegate.list(options)
    const seen = new Set(stored.map(item => item.header.id))
    const pending: SessionPersistenceSnapshot[] = []
    for (const writer of this.cloudWriters.values()) {
      if (!writer.isMaterialized && !seen.has(writer.id)) {
        pending.push({
          header: writer.header,
          formatStatus: 'current',
          revision: writer.pendingRevision,
          eventCount: 0,
        })
      }
    }
    return pending.length === 0 ? stored : [...stored, ...pending]
  }
}

/**
 * Provide cloud-optimized JSONL/Zstd persistence while keeping storage
 * resources alive until all consumers finish unloading.
 * @param ctx - plugin context owning the provider and its resources.
 * @param config - validated persistence configuration.
 */
export async function apply(ctx: Context, config: Config): Promise<void> {
  let service!: Fiber
  let delegateFiber!: Fiber
  const delegateCtx = ctx.isolate('sessionPersistence')
  ctx.effect(function* () {
    const resources = ctx.plugin({ name: 'dsh-agentarts-session-persistence-jsonl-resources', apply() {} })
    yield resources.dispose
    const delegateConfig: JsonlPersistencePlugin.Config = {
      root: config.root,
      ...(config.compression !== undefined ? { compression: config.compression } : {}),
      ...(config.listConcurrency !== undefined ? { listConcurrency: config.listConcurrency } : {}),
    }
    delegateFiber = delegateCtx.plugin(JsonlPersistencePlugin, delegateConfig)
    yield delegateFiber.dispose
    service = ctx.plugin({
      name: 'dsh-agentarts-session-persistence-jsonl-service',
      async apply(serviceCtx: Context) {
        await delegateFiber.await()
        const delegate = delegateCtx.get('sessionPersistence')
        if (delegate === undefined) {
          throw new Error('dsh-agentarts-session-persistence-jsonl: isolated JSONL delegate failed to initialize')
        }
        new CloudJsonlSessionPersistence(serviceCtx, resources.ctx, config, delegate)
      },
    })
    yield service.dispose
  }, 'dsh-agentarts-session-persistence-jsonl resources')
  await service.await()
}
