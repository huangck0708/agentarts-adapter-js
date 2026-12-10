import { createHash, randomUUID } from 'node:crypto'
import { mkdirSync, readdirSync, readFileSync, renameSync, rmSync, watch, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { acceptAnswer, mountManagedChatHooks } from './managed-chat.mjs'

export const name = 'dsh-agentarts-turn-control'
export const inject = ['agents', 'sessions', 'skills', 'userQuestions']

const success = { ok: true }
const inactive = { ok: false, message: 'No matching DSH turn is active' }
const pauseMissing = { ok: false, message: 'The turn is not paused' }
const boundary = () => ({
    entered: Promise.withResolvers(),
    released: Promise.withResolvers(),
    parked: false,
})

export function apply(ctx) {
    const mailbox = process.env.DSH_AGENTARTS_CONTROL_DIR
    const directory = process.env.DSH_AGENTARTS_CONTROL_STORE
    if (!mailbox || !directory) return

    const bySession = new Map()
    const turns = new Map()
    const sessions = ctx.sessions
    const skills = ctx.skills
    const requests = new Map()
    const snapshotPath = id => join(directory, createHash('sha256').update(id).digest('hex') + '.json')

    function writeAtomic(file, value) {
        const temporary = file + '.' + randomUUID()
        try {
            writeFileSync(temporary, JSON.stringify(value), { flag: 'wx', mode: 0o600 })
            renameSync(temporary, file)
        } finally {
            rmSync(temporary, { force: true })
        }
    }

    function forget(id) {
        const state = turns.get(id)
        state?.pause?.entered.resolve(inactive)
        state?.pause?.released.resolve()
        state?.question?.reply.resolve({ answers: [] })
        turns.delete(id)
    }

    ctx.on('agent/created', ({ agent }) => { bySession.set(agent.session.id, agent) })
    ctx.on('agent/disposed', ({ agent }) => {
        forget(agent.session.id)
        bySession.delete(agent.session.id)
    })
    mountManagedChatHooks(ctx, turns)
    ctx.on('session/event', (session, event) => {
        const state = turns.get(session.id)
        if (!state) return
        if (event.type === 'turn/start') state.turn = event.data.turn
        if (event.type === 'todo/write') state.todos = event.data.todos
        if (event.type === 'turn/end') forget(session.id)
    })

    async function waitAtBoundary(state, signal) {
        const pause = state.pause
        if (!pause) return
        signal.throwIfAborted()
        const onAbort = () => pause.released.resolve()
        signal.addEventListener('abort', onAbort, { once: true })
        try {
            pause.parked = true
            pause.entered.resolve(success)
            await pause.released.promise
            signal.throwIfAborted()
        } finally {
            signal.removeEventListener('abort', onAbort)
        }
    }

    ctx.on('agent/pre-step', async ({ agent, signal }, next) => {
        const state = turns.get(agent.session.id)
        if (!state) return next()
        const snapshot = state.restore
        if (snapshot) {
            signal.throwIfAborted()
            state.restore = undefined
            agent.session.append('todo/write', { todos: snapshot })
            // Retain the handoff until the restored Todo is durable in the new turn.
            state.restoring = sessions.flush(agent.session)
            await state.restoring
            rmSync(snapshotPath(agent.session.id), { force: true })
            state.restoring = undefined
        }
        await waitAtBoundary(state, signal)
        return next()
    })
    ctx.on('agent/turn-stopping', async ({ agent, signal }) => {
        const state = turns.get(agent.session.id)
        if (state) await waitAtBoundary(state, signal)
    })

    async function control({ command, sessionId, runId, payload }, signal) {
        if (typeof sessionId !== 'string' || typeof runId !== 'string') return inactive
        const agent = bySession.get(sessionId)
        if (!agent) return inactive
        const previous = turns.get(sessionId)
        if (command === 'prepare') {
            if (previous || agent.status !== 'idle') return inactive
            for (const name of payload?.skills ?? []) {
                const candidate = /^[a-z0-9]+(?:-[a-z0-9]+)*$/.test(name) &&
                    await skills.get(name, { scope: agent, cwd: agent.session.header.cwd, signal })
                if (!candidate || !candidate.invocation.userInvocable) return {
                    ok: false, code: 'invalid_skill', message: `Skill "${name}" is not configured for this workspace`,
                }
            }
            signal.throwIfAborted()
            if (turns.has(sessionId) || bySession.get(sessionId) !== agent || agent.status !== 'idle') return inactive
            let restore
            try {
                restore = JSON.parse(readFileSync(snapshotPath(sessionId), 'utf8'))
                if (!Array.isArray(restore)) throw new Error('Invalid saved Todo')
            } catch (error) {
                if (error.code !== 'ENOENT') throw error
            }
            turns.set(sessionId, { runId, restore, todos: restore ?? [] })
            return success
        }
        if (!previous || previous.runId !== runId) return inactive
        const state = previous
        if (command === 'release') {
            forget(sessionId)
            return success
        }
        if (state.stopping) return inactive
        if (command === 'answer') return acceptAnswer(state, payload) ? success : inactive
        if (command === 'pause') {
            if (state.pause) return { ok: false, message: 'A pause is already pending or active' }
            const pause = boundary()
            const onClose = () => {
                if (pause.parked || state.stopping || state.pause !== pause) return
                state.pause = undefined
                pause.entered.resolve(inactive)
            }
            signal.addEventListener('abort', onClose, { once: true })
            state.pause = pause
            if (signal.aborted) onClose()
            try { return await pause.entered.promise }
            finally { signal.removeEventListener('abort', onClose) }
        }
        if (command === 'resume') {
            if (!state.pause?.parked) return pauseMissing
            const pause = state.pause
            state.pause = undefined
            pause.released.resolve()
            return success
        }
        if (command !== 'cancel' && (command !== 'supplement' || state.turn === undefined)) return inactive
        if (state.restoring) {
            await state.restoring
            if (turns.get(sessionId) !== state || state.stopping) return inactive
        }

        const file = snapshotPath(sessionId)
        if (command === 'supplement') {
            mkdirSync(directory, { recursive: true, mode: 0o700 })
            writeAtomic(file, state.todos)
        } else {
            rmSync(file, { force: true })
            if (state.todos.length) agent.session.append('todo/write', { todos: [] })
        }
        state.stopping = true
        // Keep the boundary closed until the ACP owner cancels its prompt.
        // Cancelling the Agent directly can settle the prompt before ACP records the cancellation.
        state.pause ??= boundary()
        state.pause.entered.resolve(inactive)
        return success
    }

    const responsePath = name => join(mailbox, name.replace(/\.request$/, '.response'))
    async function respond(name, signal) {
        let result
        try {
            const contents = readFileSync(join(mailbox, name), 'utf8')
            if (contents.length > 16 * 1024 * 1024) throw new Error('Invalid control request')
            result = await control(JSON.parse(contents), signal)
        } catch (error) {
            if (error.code === 'ENOENT') return
            ctx.logger.warn('DSH turn control failed: %s', error instanceof Error ? error.message : String(error))
            result = { ok: false, message: 'DSH turn control failed' }
        }
        if (!signal.aborted) writeAtomic(responsePath(name), result)
    }
    function scan() {
        try {
            const files = new Set(readdirSync(mailbox).filter(name => /^[a-f0-9-]{36}\.request$/.test(name)))
            for (const [name, controller] of requests) {
                if (files.has(name)) continue
                controller.abort()
                rmSync(responsePath(name), { force: true })
                requests.delete(name)
            }
            for (const name of files) {
                if (requests.has(name)) continue
                const controller = new AbortController()
                requests.set(name, controller)
                void respond(name, controller.signal).catch(error => ctx.logger.warn('DSH turn control response: %s', error.message))
            }
        } catch (error) {
            if (error.code !== 'ENOENT') ctx.logger.warn('DSH turn control mailbox: %s', error.message)
        }
    }
    // The scan also covers coalesced filesystem notifications.
    const watcher = watch(mailbox, { persistent: false }, scan)
    watcher.on('error', error => ctx.logger.warn('DSH turn control watcher: %s', error.message))
    const timer = setInterval(scan, 500)
    timer.unref()
    writeFileSync(join(mailbox, 'ready'), '', { mode: 0o600 })
    ctx.on('dispose', () => {
        watcher.close()
        clearInterval(timer)
        for (const controller of requests.values()) controller.abort()
        for (const id of turns.keys()) forget(id)
    })
}
