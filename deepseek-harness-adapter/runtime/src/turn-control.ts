import { randomUUID } from 'node:crypto'
import { mkdirSync } from 'node:fs'
import { access, readFile, rename, rm, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import type { TurnInterruptIntent, TurnInterruptResult } from './types.js'

export const TURN_CONTROL_PATCH = fileURLToPath(new URL(
    '../../plugins/dsh-agentarts-turn-control/cordis.patch.yml', import.meta.url,
))

type Command = TurnInterruptIntent | 'prepare' | 'release' | 'answer'

/** One private control directory per ACP child. Each request is published atomically. */
export class TurnControlClient {
    private readonly mailbox: string
    readonly env: Record<string, string>

    constructor(directory: string, dataDirectory: string) {
        this.mailbox = join(directory, 'control-' + randomUUID())
        mkdirSync(this.mailbox, { mode: 0o700 })
        this.env = {
            DSH_AGENTARTS_CONTROL_DIR: this.mailbox,
            DSH_AGENTARTS_CONTROL_STORE: resolve(dataDirectory, '.agentarts-managed-chat', 'supplements'),
        }
    }

    async request(command: Command, sessionId: string, runId: string, signal?: AbortSignal, payload?: object):
    Promise<TurnInterruptResult | undefined> {
        if (!await access(join(this.mailbox, 'ready')).then(() => true, () => false)) return
        const timeout = command === 'pause' ? undefined : AbortSignal.timeout(5000)
        const cancellation = signal && timeout ? AbortSignal.any([signal, timeout]) : signal ?? timeout
        cancellation?.throwIfAborted()
        const base = join(this.mailbox, randomUUID())
        const request = base + '.request'
        const temporary = base + '.tmp'
        try {
            await writeFile(temporary, JSON.stringify({ command, sessionId, runId, payload }), { flag: 'wx', mode: 0o600 })
            cancellation?.throwIfAborted()
            await rename(temporary, request)
            for (;;) {
                cancellation?.throwIfAborted()
                const body = await readFile(base + '.response', 'utf8').catch((error: NodeJS.ErrnoException) => {
                    if (error.code !== 'ENOENT') throw error
                })
                if (body !== undefined) {
                    const result = JSON.parse(body)
                    if (typeof result?.ok !== 'boolean') throw new Error('Invalid DSH control response')
                    return result as TurnInterruptResult
                }
                await delay(25, undefined, { signal: cancellation })
            }
        } finally {
            await rm(request, { force: true })
            await rm(temporary, { force: true })
        }
    }
}
