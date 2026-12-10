import { mkdtemp, readdir, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import { apply } from '../../plugins/dsh-agentarts-turn-control/index.mjs'
import { TurnControlClient } from '../src/turn-control.js'

type Hook = (...args: any[]) => unknown
let directory: string
let dispose: (() => void) | undefined

beforeEach(async () => { directory = await mkdtemp(join(tmpdir(), 'dsh-turn-control-test-')) })
afterEach(async () => {
    dispose?.()
    dispose = undefined
    vi.unstubAllEnvs()
    await rm(directory, { recursive: true, force: true })
})

function startPlugin() {
    dispose?.()
    const client = new TurnControlClient(directory, directory)
    for (const [key, value] of Object.entries(client.env)) vi.stubEnv(key, value)
    const hooks = new Map<string, Hook[]>()
    const emit = (name: string, ...args: unknown[]) => hooks.get(name)?.map(hook => hook(...args))
    const flush = vi.fn(async () => {})
    const get = vi.fn(async (name: string) => name === 'available' ? { invocation: { userInvocable: true } } : undefined)
    apply({
        sessions: { flush },
        skills: { get },
        logger: { warn: vi.fn() },
        on(name: string, hook: Hook) { hooks.set(name, [...hooks.get(name) ?? [], hook]) },
    })
    dispose = () => { emit('dispose') }
    function createAgent(id: string) {
        const session = { id, header: { cwd: directory }, append: vi.fn((type: string, data: unknown) => {
            emit('session/event', session, { type, data })
        }) }
        const agent = { session, status: 'idle' }
        emit('agent/created', { agent })
        return {
            agent,
            append: session.append,
            beforeStep(signal: AbortSignal, next: () => Promise<unknown>) {
                return emit('agent/pre-step', { agent, signal }, next)?.[0] as Promise<unknown>
            },
        }
    }
    return { client, createAgent, emit, flush, get }
}

async function waitForPauseRequest(client: TurnControlClient, run: string) {
    // The mailbox is atomically published. Waiting for a second command's response
    // also lets the plugin process the queued pause without guessing a sleep duration.
    await vi.waitFor(async () => {
        const files = await readdir(client.env.DSH_AGENTARTS_CONTROL_DIR)
        expect(files.some(file => file.endsWith('.request'))).toBe(true)
    })
    expect(await client.request('resume', 'session', run)).toMatchObject({ ok: false, message: 'The turn is not paused' })
}

it('acknowledges pause at the step boundary, rejects stale run IDs, and releases the original step on resume', async () => {
    const { client, createAgent } = startPlugin()
    const agent = createAgent('session')
    expect(await client.request('prepare', 'session', 'live')).toEqual({ ok: true })
    agent.append('turn/start', { turn: 1 })

    const pause = client.request('pause', 'session', 'live', AbortSignal.timeout(4000))
    await waitForPauseRequest(client, 'live')
    const next = vi.fn(async () => 'same step')
    const step = agent.beforeStep(AbortSignal.timeout(4000), next)
    expect(await pause).toEqual({ ok: true })
    expect(next).not.toHaveBeenCalled()
    expect(await client.request('resume', 'session', 'previous-run')).toMatchObject({ ok: false })
    expect(next).not.toHaveBeenCalled()
    expect(await client.request('resume', 'session', 'live')).toEqual({ ok: true })
    expect(await step).toBe('same step')
    expect(next).toHaveBeenCalledTimes(1)
})

it('withdraws a pending pause when the control request is aborted and leaves the turn runnable', async () => {
    const { client, createAgent } = startPlugin()
    const agent = createAgent('session')
    expect(await client.request('prepare', 'session', 'live')).toEqual({ ok: true })
    agent.append('turn/start', { turn: 1 })

    const cancellation = new AbortController()
    const pause = client.request('pause', 'session', 'live', cancellation.signal)
    const rejected = expect(pause).rejects.toThrow()
    await waitForPauseRequest(client, 'live')
    cancellation.abort()
    await rejected
    expect(await client.request('resume', 'session', 'live')).toMatchObject({ ok: false })
    const next = vi.fn(async () => 'continued')
    expect(await agent.beforeStep(AbortSignal.timeout(4000), next)).toBe('continued')
})

it('does not execute a parked step after the owning turn is cancelled', async () => {
    const { client, createAgent } = startPlugin()
    const agent = createAgent('session')
    expect(await client.request('prepare', 'session', 'live')).toEqual({ ok: true })
    agent.append('turn/start', { turn: 1 })

    const pause = client.request('pause', 'session', 'live', AbortSignal.timeout(4000))
    await waitForPauseRequest(client, 'live')
    const cancellation = new AbortController()
    const next = vi.fn(async () => {})
    const step = agent.beforeStep(cancellation.signal, next)
    expect(await pause).toEqual({ ok: true })
    cancellation.abort(new Error('turn cancelled'))
    await expect(step).rejects.toThrow('turn cancelled')
    expect(next).not.toHaveBeenCalled()
    agent.append('turn/end', { turn: 1 })
    expect(await client.request('resume', 'session', 'live')).toMatchObject({ ok: false })
    expect(await client.request('prepare', 'session', 'new')).toEqual({ ok: true })
    await agent.beforeStep(new AbortController().signal, next)
    expect(next).toHaveBeenCalledTimes(1)
})

it('retains the supplement Todo across plugin restart until the owning session flushes the restored plan', async () => {
    const plan = [{ content: 'Carry this across turns', status: 'in_progress' }]
    const first = startPlugin()
    const original = first.createAgent('session')
    expect(await first.client.request('prepare', 'session', 'old')).toEqual({ ok: true })
    original.append('turn/start', { turn: 1 })
    original.append('todo/write', { todos: plan })
    expect(await first.client.request('supplement', 'session', 'old')).toEqual({ ok: true })
    const snapshots = first.client.env.DSH_AGENTARTS_CONTROL_STORE
    expect(await readdir(snapshots)).toHaveLength(1)
    original.append('turn/end', { turn: 1 })

    const restarted = startPlugin()
    const other = restarted.createAgent('other-session')
    expect(await restarted.client.request('prepare', 'other-session', 'separate')).toEqual({ ok: true })
    await other.beforeStep(new AbortController().signal, async () => {})
    expect(other.append).not.toHaveBeenCalled()
    expect(await readdir(snapshots)).toHaveLength(1)

    const resumed = restarted.createAgent('session')
    expect(await restarted.client.request('prepare', 'session', 'new')).toEqual({ ok: true })
    resumed.append('turn/start', { turn: 2 })
    const committed = Promise.withResolvers<void>()
    restarted.flush.mockReturnValueOnce(committed.promise)
    const next = vi.fn(async () => 'continued')
    const step = resumed.beforeStep(new AbortController().signal, next)
    expect(resumed.append).toHaveBeenLastCalledWith('todo/write', { todos: plan })
    expect(next).not.toHaveBeenCalled()
    expect(await readdir(snapshots)).toHaveLength(1)
    committed.resolve()
    expect(await step).toBe('continued')
    expect(await readdir(snapshots)).toEqual([])
    expect(await restarted.client.request('cancel', 'session', 'new')).toEqual({ ok: true })
    expect(resumed.append).toHaveBeenLastCalledWith('todo/write', { todos: [] })
})

it('rejects unconfigured skills before reserving a turn and validates the next request in its agent workspace', async () => {
    const { client, createAgent, get } = startPlugin()
    const { agent } = createAgent('session')
    const rejected = await client.request('prepare', 'session', 'invalid', undefined, { skills: ['unknown'] })
    expect(rejected).toMatchObject({ ok: false, code: 'invalid_skill' })
    const accepted = await client.request('prepare', 'session', 'valid', undefined, { skills: ['available'] })
    expect(accepted).toEqual({ ok: true })
    expect(get).toHaveBeenLastCalledWith('available', { scope: agent, cwd: directory, signal: expect.any(AbortSignal) })
})

it('projects a DSH plan confirmation and routes only its own answer back to DSH', async () => {
    const { client, createAgent, emit } = startPlugin()
    const { agent } = createAgent('session')
    expect(await client.request('prepare', 'session', 'live')).toEqual({ ok: true })
    const send = vi.spyOn(process.stdout, 'write').mockImplementation(() => true)
    const next = vi.fn()
    let publication: string
    let decision: unknown
    try {
        decision = emit('user-questions/request', { agent, questions: [
            { id: 'native-plan-id', question: 'Approve this plan?', detail: 'Review a temporary file',
                intent: { kind: 'plan-review' }, options: [{ label: 'Approve' }, { label: 'Keep planning' }] },
        ] }, next)?.[0]
        publication = String(send.mock.calls[0]?.[0])
    } finally { send.mockRestore() }
    const { update } = JSON.parse(publication).params
    expect(update).toMatchObject({ sessionUpdate: 'agentarts_question', source: 'confirm_interrupt',
        questions: [{ question: 'Approve this plan?\n\nReview a temporary file' }] })
    expect(next).not.toHaveBeenCalled()
    const answers = [{ selected_options: ['Keep planning'], custom_input: 'Add a dry run' }]
    expect(await client.request('answer', 'session', 'live', undefined, { id: 'older-question', answers }))
        .toMatchObject({ ok: false })
    const answer = { id: update.id, answers }
    expect(await client.request('answer', 'session', 'live', undefined, answer)).toEqual({ ok: true })
    await expect(decision).resolves.toEqual({ answers: [
        { id: 'native-plan-id', selected: ['Keep planning'], custom: 'Add a dry run' },
    ] })
    expect(await client.request('answer', 'session', 'live', undefined, answer)).toMatchObject({ ok: false })
})
