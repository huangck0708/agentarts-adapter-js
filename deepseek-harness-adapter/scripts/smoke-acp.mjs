/** Run the packaged rc.3 CLI and both adapter plugins with a loopback-only model. */
import { createServer } from 'node:http'
import { once } from 'node:events'
import { access, mkdir, mkdtemp, readdir, readFile, realpath, rm, symlink, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'
import assert from 'node:assert/strict'
import { setTimeout as delay } from 'node:timers/promises'
import { AcpRuntime, loadConfig } from '../runtime/dist/index.js'
import { DshRunner } from '../adapter/dist/dsh.js'
import { startHostedHarness } from '../adapter/dist/app.js'

const cli = process.argv[2]
if (!cli) throw new Error('Usage: node scripts/smoke-acp.mjs path/to/@deepseek-ai/dsh/lib/bin.js')
const root = await mkdtemp(path.join(tmpdir(), 'agentarts-real-acp-'))
const workspace = path.join(root, 'workspace')
const deniedFile = path.join(workspace, 'approval-fixture.txt')
await mkdir(workspace)
const modelRequests = []
let askPermission = false
let sentPermissionTool = false
let nextTodoStep
let heldModelStep
let nextInteraction
let nextText
let nextUsage
const todo = { content: 'Retain the original plan during supplement', status: 'in_progress' }
const server = createServer(async (req, res) => {
    let body = ''
    for await (const chunk of req) body += chunk
    if (!req.url?.includes('/messages')) { res.writeHead(404).end(); return }
    modelRequests.push(JSON.parse(body))
    const held = heldModelStep
    heldModelStep = undefined
    if (held) {
        res.once('close', held.closed.resolve)
        held.entered.resolve()
        await held.release.promise
        if (res.destroyed) return
    }
    const todoStep = nextTodoStep
    nextTodoStep = undefined
    if (todoStep) {
        todoStep.entered.resolve()
        await todoStep.release.promise
        heldModelStep = todoStep.holdNext
    }
    const requestPermission = !todoStep && askPermission && !sentPermissionTool
    sentPermissionTool ||= requestPermission
    const toolInput = {
        file_path: deniedFile,
        content: 'ACP permission smoke test',
        sandbox_permissions: 'workspace-write',
        justification: 'Test the permission prompt for a temporary fixture file.',
    }
    const interaction = nextInteraction
    nextInteraction = undefined
    const text = nextText ?? 'local answer'
    const usage = nextUsage ?? { input_tokens: 1, output_tokens: 0 }
    nextText = undefined
    nextUsage = undefined
    const tool = todoStep ? { name: 'todo_write', input: { todos: [todo] } }
        : requestPermission ? { name: 'write', input: toolInput } : interaction
    res.writeHead(200, { 'content-type': 'text/event-stream' })
    for (const event of [
        { type: 'message_start', message: { id: 'local', type: 'message', role: 'assistant', model: 'fixture',
            content: [], usage } },
        ...(tool ? [
            { type: 'content_block_start', index: 0, content_block: { type: 'tool_use',
                name: tool.name, id: 'fixture-tool-' + modelRequests.length, input: {} } },
            { type: 'content_block_delta', index: 0, delta: { type: 'input_json_delta',
                partial_json: JSON.stringify(tool.input) } },
        ] : [
            { type: 'content_block_start', index: 0, content_block: { type: 'text', text: '' } },
            { type: 'content_block_delta', index: 0, delta: { type: 'text_delta', text } },
        ]),
        { type: 'content_block_stop', index: 0 },
        { type: 'message_delta', delta: { stop_reason: tool ? 'tool_use' : 'end_turn', stop_sequence: null }, usage: { output_tokens: 2 } },
        { type: 'message_stop' },
    ]) res.write('event: ' + event.type + '\ndata: ' + JSON.stringify(event) + '\n\n')
    res.end()
})
server.listen(0, '127.0.0.1')
await once(server, 'listening')
let runtime
let managedRunner
let hosted
let releaseModel
let releaseCleanup

async function* frames(response) {
    assert.equal(response.status, 200)
    let buffer = ''
    for await (const chunk of response.body.pipeThrough(new TextDecoderStream())) {
        buffer += chunk
        for (let end; (end = buffer.indexOf('\n\n')) >= 0;) {
            const frame = buffer.slice(0, end)
            buffer = buffer.slice(end + 2)
            const event = frame.match(/^event: (.*)$/m)?.[1]
            const data = JSON.parse(frame.match(/^data: (.*)$/m)[1])
            assert.notEqual(event, 'chat.error', JSON.stringify(data))
            yield { id: frame.match(/^id: (.*)$/m)?.[1], event, data }
        }
    }
}

async function until(stream, event) {
    for (;;) {
        const next = await stream.next()
        assert.ok(!next.done, 'SSE ended before ' + event)
        if (next.value.event === event) return next.value.data
    }
}

function modelGate() {
    return { entered: Promise.withResolvers(), release: Promise.withResolvers(), closed: Promise.withResolvers() }
}

async function withDeadline(work) {
    const deadline = AbortSignal.timeout(15000)
    return Promise.race([work, once(deadline, 'abort').then(() => { throw deadline.reason })])
}

function waitForModel(step) {
    return withDeadline(step.entered.promise)
}

try {
    const base = 'http://127.0.0.1:' + server.address().port + '/anthropic'
    const patch = path.join(root, 'local-model.yaml')
    const skillRoot = path.join(root, 'skills')
    const skillDir = path.join(skillRoot, 'review-fixture')
    await mkdir(skillDir, { recursive: true })
    await writeFile(path.join(skillDir, 'SKILL.md'),
        '---\nname: review-fixture\ndescription: Review fixture files\n---\nXYZ_ONLY_SELECTED_SKILL_INSTRUCTIONS\n')
    const planMarker = path.join(root, 'arm-plan-mode')
    const planFixture = path.join(root, 'plan-fixture.mjs')
    await writeFile(planFixture, `
        import { rmSync, existsSync } from 'node:fs'
        export const name = 'smoke-plan-fixture'
        export const inject = ['agents']
        export function apply(ctx) {
            ctx.on('agent/created', ({ agent }) => {
                const marker = ${JSON.stringify(planMarker)}
                if (!existsSync(marker)) return
                rmSync(marker)
                agent.session.append('plan/mode', { active: true })
            })
        }
    `)
    await writeFile(patch, JSON.stringify([
        { id: 'llm-deepseek', config: { baseURL: base, models: [{ id: 'fixture' }] } },
        { id: 'acp', config: { provider: 'deepseek-official', model: 'fixture' } },
        { id: 'session-persistence-jsonl', config: { root: path.join(root, 'sessions'), compression: 'none' } },
        { id: 'session-log-deepseek', disabled: true },
        { id: 'skill-filesystem', config: { customSkillDirs: [skillRoot], includeDefaultRoots: false, watch: false } },
        { insert: [{ id: 'smoke-plan-fixture', name: planFixture }] },
    ]))
    const cfg = loadConfig({ PATH: process.env.PATH, SystemRoot: process.env.SystemRoot, TEMP: root, TMP: root,
        HOME: root, USERPROFILE: root, DSH_HOME: path.join(root, '.dsh'), DSH_AGENT_CWD: workspace, DSH_ACP_MODEL: 'fixture',
        DEEPSEEK_API_KEY: 'local-only', DEEPSEEK_BASE_URL: base, DSH_TELEMETRY_DISABLED: '1' })
    cfg.acpEnv.DSH_PERMISSION_MODE = 'read-only'
    cfg.acpEnv.AGENTRUN_DIR = root
    cfg.acpCommand = process.execPath
    cfg.acpArgs = [path.resolve(cli), ...cfg.acpArgs, '--patch', patch]
    cfg.promptTimeoutMs = 15000
    runtime = new AcpRuntime(cfg)
    await runtime.start()
    for (const reused of [false, true]) {
        const run = await runtime.runTurn({ sessionId: 'real', prompt: 'say hello', systemPrompt: 'local-smoke-persona' })
        const events = []
        for await (const e of run.events) events.push(e)
        const result = await run.result
        assert.equal(result.output, 'local answer', JSON.stringify(result.error))
        assert.ok(events.some(e => e.type === 'session' && e.reused === reused))
        assert.ok(events.some(e => e.type === 'text_delta' && e.token === true), 'token plugin')
    }
    assert.ok(modelRequests.some(request => JSON.stringify(request.system).includes('local-smoke-persona')), 'system prompt plugin')
    askPermission = true
    const turn = await runtime.runTurn({ sessionId: 'real', prompt: 'request a permission decision' },
        undefined, { interactivePermissions: true })
    let approval
    for await (const event of turn.events) {
        if (event.type !== 'permission_request') continue
        approval = event
        break
    }
    assert.ok(approval, 'DSH emits a permission request')
    await assert.rejects(access(deniedFile), { code: 'ENOENT' })
    const reject = approval.options.find(option => option.kind === 'reject_once')
    assert.ok(reject, 'DSH advertises a reject option')
    assert.equal(turn.answerPermission(approval.requestId, reject.optionId), true)
    for await (const _event of turn.events) { /* drain the resumed turn */ }
    assert.equal((await turn.result).output, 'local answer')
    await assert.rejects(access(deniedFile), { code: 'ENOENT' })

    await runtime.dispose()
    runtime = undefined
    const workspaceAlias = path.join(root, 'workspace-alias')
    const otherProject = path.join(workspace, 'other-project')
    await symlink(workspace, workspaceAlias, process.platform === 'win32' ? 'junction' : 'dir')
    await mkdir(otherProject)
    const managedConfig = { ...cfg, workspaceCwd: workspaceAlias }
    const request = {
        principal: { tenantId: 'deployment', subject: 'client' },
        sessionId: 'managed-session',
        requestId: 'managed-first',
        query: 'first Managed Chat turn',
    }
    const executionSignal = new AbortController().signal
    managedRunner = new DshRunner(managedConfig)
    const first = await managedRunner.runManagedTurn(request, executionSignal)
    for await (const _event of first.events) { /* drain the turn */ }
    const firstResult = await first.result
    assert.ok(firstResult.ok)
    const binding = { acpSessionId: firstResult.acpSessionId, cwd: await realpath(workspace) }
    assert.deepEqual(await managedRunner.getManagedSession(request.principal, request.sessionId), binding)
    await managedRunner.dispose()

    managedRunner = new DshRunner(managedConfig)
    assert.deepEqual(await managedRunner.getManagedSession(request.principal, request.sessionId), binding)
    assert.equal(await managedRunner.getManagedSession({ ...request.principal, subject: 'other-client' }, request.sessionId), undefined)
    await assert.rejects(managedRunner.runManagedTurn({ ...request, cwd: otherProject }, executionSignal), { code: 'session_cwd_mismatch' })
    await assert.rejects(managedRunner.runManagedTurn({ ...request, cwd: root }, executionSignal), { statusCode: 400 })
    const continued = await managedRunner.runManagedTurn({
        ...request, requestId: 'managed-second', query: 'continue Managed Chat', cwd: workspace,
    }, executionSignal)
    const events = []
    for await (const event of continued.events) events.push(event)
    assert.ok(events.some(event => event.type === 'session' && event.reused))
    assert.ok(events.some(event => event.type === 'run_started' && event.requestId === 'managed-second'))
    assert.deepEqual(await continued.result, { ...firstResult, thought: '' })
    console.log('OK: real DSH resumes the original session through an equivalent workspace path after restart')
    await managedRunner.dispose()
    const token = 'smoke-approval-token-with-32-bytes-minimum'
    process.env.AGENTARTS_PROTOCOL_TOKEN = token
    process.env.AGENTARTS_PROTOCOL_STORAGE_DIR = root
    process.env.AGENTARTS_EVENT_STORAGE_DIR = root
    sentPermissionTool = false
    managedRunner = new DshRunner(cfg)
    hosted = startHostedHarness(managedRunner, { host: '127.0.0.1', port: 0, maxConcurrency: 1 })
    await once(hosted.main, 'listening')
    let url = 'http://127.0.0.1:' + hosted.main.address().port + '/v1/chat'
    const headers = { authorization: 'Bearer ' + token, 'content-type': 'application/json' }
    function post(route, body, session = 'real-http', clientSignal) {
        const deadline = AbortSignal.timeout(90000)
        return fetch(url + '/' + route, { method: 'POST', headers: { ...headers, 'x-hw-agentarts-session-id': session },
            body: JSON.stringify(body), signal: clientSignal ? AbortSignal.any([deadline, clientSignal]) : deadline })
    }
    async function invoke(body, session) {
        const response = await post('completions', body, session)
        const text = await response.text()
        assert.equal(response.status, 200, text)
        return text
    }
    const firstSse = await invoke({ query: 'request one real HTTP approval' })
    assert.doesNotMatch(firstSse, /event: chat.final/)
    const asked = firstSse.match(/event: chat.ask_user_question\ndata: (.+)/)
    assert.ok(asked, firstSse)
    const question = JSON.parse(asked[1])
    const secondSse = await invoke({ request_id: question.request_id, source: question.source, status: 'answered',
        answers: [{ selected_options: ['Reject'] }] })
    assert.match(secondSse, /event: chat.final/)
    assert.match(secondSse, /local answer/)
    await assert.rejects(access(deniedFile), { code: 'ENOENT' })
    console.log('OK: real DSH ACP session recovery and two-response Managed Chat approval over HTTP')

    askPermission = false
    const longAnswer = '界😀'.repeat(1700)
    nextText = longAnswer
    nextUsage = { input_tokens: 1, output_tokens: 0, cache_read_input_tokens: 2, cache_creation_input_tokens: 3 }
    const skillSse = await invoke({ query: 'Use the selected skills', skills: ['review-fixture'] }, 'skill-turn')
    assert.match(JSON.stringify(modelRequests.at(-1).messages), /XYZ_ONLY_SELECTED_SKILL_INSTRUCTIONS/)
    const deltas = [...skillSse.matchAll(/event: chat.delta\ndata: (.+)/g)].map(match => JSON.parse(match[1]).content)
    assert.ok(deltas.every(text => text.length <= 2048))
    assert.equal(deltas.join(''), longAnswer)
    const metadata = JSON.parse(skillSse.match(/event: chat.usage_metadata\ndata: (.+)/)[1]).metadata
    assert.equal(metadata.usage_metadata.model_name, 'fixture')
    assert.equal(metadata.usage_metadata.input_tokens, 6)
    assert.equal(metadata.usage_metadata.output_tokens, 2)
    assert.equal(metadata.usage_metadata.cache_read_tokens, 2)
    assert.equal(metadata.usage_metadata.cache_write_tokens, 3)
    assert.equal(metadata.usage_metadata.cache_authoritative, true)
    assert.ok(metadata.total_latency_ms >= metadata.ttft_ms)
    const skillUsage = JSON.parse(skillSse.match(/event: chat.usage_summary\ndata: (.+)/)[1]).usage
    assert.equal(skillUsage.total_tokens, 8)
    assert.equal(skillUsage.cache_hit_rate, '33.33%')
    const history = await fetch(url + '/history?page_idx=1', { headers: { ...headers, 'x-hw-agentarts-session-id': 'skill-turn' } })
    const historyText = await history.text()
    assert.match(historyText, /chat.usage_metadata/)
    assert.match(historyText, /chat.usage_summary/)
    assert.match(historyText, /"status":"done"/)
    const beforeInvalidSkills = modelRequests.length
    const invalid = await post('completions', { query: 'Invalid skill', skills: ['missing-fixture'] }, 'invalid-skill')
    assert.equal(invalid.status, 400, await invalid.text())
    assert.equal(modelRequests.length, beforeInvalidSkills)
    console.log('OK: real DSH selected skill instructions, unknown-skill validation and usage in chat/history')

    async function answerInteraction(session, source, interaction, answers) {
        nextInteraction = interaction
        const first = await invoke({ query: 'Ask me before continuing' }, session)
        const payload = JSON.parse(first.match(/event: chat.ask_user_question\ndata: (.+)/)?.[1] ?? 'null')
        assert.ok(payload, first)
        assert.equal(payload.source, source)
        assert.doesNotMatch(first, /event: chat.final/)
        const answer = { request_id: payload.request_id, source, status: 'answered', answers }
        const wrongSource = source === 'confirm_interrupt' ? 'ask_user_interrupt' : 'confirm_interrupt'
        const wrong = await post('completions', { ...answer, source: wrongSource }, session)
        assert.equal(wrong.status, 404, await wrong.text())
        const resumed = await invoke(answer, session)
        assert.match(resumed, /event: chat.final/)
        const duplicate = await post('completions', answer, session)
        assert.equal(duplicate.status, 404, await duplicate.text())
        return payload
    }
    await answerInteraction('agent-question', 'ask_user_interrupt', {
        name: 'ask_user_question', input: { questions: [
            { id: 'mode', question: 'Which paths?', multi_select: true, options: [{ label: 'Read' }, { label: 'List' }] },
            { id: 'details', question: 'Any details?' },
        ] },
    }, [{ selected_options: ['Read', 'List'] }, { selected_options: [], custom_input: 'fixture-user-details' }])
    assert.match(JSON.stringify(modelRequests.at(-1).messages), /fixture-user-details/)
    await writeFile(planMarker, '')
    const plan = await answerInteraction('plan-review', 'confirm_interrupt', {
        name: 'exit_plan_mode', input: { plan: '# Fixture plan\nReview the temporary workspace.' },
    }, [{ selected_options: ['Approve'] }])
    assert.match(plan.questions[0].question, /Fixture plan/)
    assert.match(JSON.stringify(modelRequests.at(-1).messages), /Plan approved/)
    console.log('OK: real DSH proactive questions and plan confirmation resume the original turns')

    async function responseFrames(body, session) {
        return Array.fromAsync(frames(await post('completions', body, session)))
    }
    async function expectNoExecutionSlot() {
        const blocked = await post('completions', { query: 'competing execution' }, 'other-session')
        assert.equal(blocked.status, 503, await blocked.text())
    }
    const repeatedTool = { name: 'ask_user_question', input: { questions: [
        { id: 'same-choice', question: 'Continue?', options: [{ label: 'Yes' }, { label: 'No' }] },
    ] } }
    const repeatedSession = 'two-questions'
    const beforeRepeatedQuestions = modelRequests.length
    nextInteraction = repeatedTool
    const firstFrames = await responseFrames({ query: 'Ask me twice in one turn' }, repeatedSession)
    const turnId = firstFrames[0].data.request_id
    const firstQuestion = firstFrames.at(-1)
    assert.equal(firstQuestion.event, 'chat.ask_user_question')
    assert.equal(firstQuestion.id, turnId)
    assert.notEqual(firstQuestion.data.request_id, turnId)
    await expectNoExecutionSlot()
    const answer = { request_id: firstQuestion.data.request_id, status: 'answered',
        source: 'ask_user_interrupt', answers: [{ selected_options: ['Yes'] }] }

    nextInteraction = repeatedTool
    const secondQuestion = (await responseFrames(answer, repeatedSession)).at(-1)
    assert.equal(secondQuestion.event, 'chat.ask_user_question')
    assert.equal(secondQuestion.id, turnId)
    assert.notEqual(secondQuestion.data.request_id, firstQuestion.data.request_id)
    assert.equal(secondQuestion.data.source, firstQuestion.data.source)
    assert.deepEqual(secondQuestion.data.questions, firstQuestion.data.questions)
    const replay = await post('completions', answer, repeatedSession)
    assert.equal(replay.status, 404, await replay.text())
    assert.equal(modelRequests.length, beforeRepeatedQuestions + 2, 'replay never releases the second question')
    await expectNoExecutionSlot()
    const completed = await responseFrames({ ...answer, request_id: secondQuestion.data.request_id }, repeatedSession)
    assert.equal(completed.at(-1).event, 'chat.final')
    assert.equal(completed.at(-1).data.request_id, turnId)
    assert.equal(modelRequests.length, beforeRepeatedQuestions + 3)
    console.log('OK: real DSH asks twice in one turn, rejects replay with HTTP 404 and resumes only with the current question ID')

    async function verifyStreamCancellation(mode) {
        const step = modelGate()
        heldModelStep = step
        releaseModel = step.release.resolve
        const injected = Promise.withResolvers()
        const backend = Promise.withResolvers()
        const cleanup = Promise.withResolvers()
        releaseCleanup = cleanup.resolve
        const runManagedTurn = managedRunner.runManagedTurn.bind(managedRunner)
        const session = 'stream-' + mode
        const client = new AbortController()
        managedRunner.runManagedTurn = async (request, signal) => {
            const turn = await runManagedTurn(request, signal)
            if (request.sessionId !== session) return turn
            backend.resolve({ turn, signal })
            return {
                ...turn,
                // Hold Adapter cleanup after real ACP cancellation, to check the SDK permit lifetime.
                result: turn.result.then(async result => { await cleanup.promise; return result }),
                events: mode === 'sdk-error' ? (async function* () {
                    await injected.promise
                    yield { type: 'managed_question', id: 'invalid-questions', source: 'ask_user_interrupt', questions: [] }
                })() : turn.events,
            }
        }
        try {
            const opening = post('completions', { query: 'Block a real model request' }, session, client.signal)
            await waitForModel(step)
            const response = await opening
            assert.equal(response.status, 200)
            await expectNoExecutionSlot()

            if (mode === 'sdk-error') {
                injected.resolve()
                const wire = await response.text()
                assert.match(wire, /event: chat\.processing_status/)
                assert.match(wire, /event: chat\.error/)
            } else {
                client.abort()
                await assert.rejects(response.text(), { name: 'AbortError' })
            }
            const { turn, signal } = await withDeadline(backend.promise)
            if (mode === 'client-disconnect' && !signal.aborted) {
                // The client observes its abort before the server receives the socket close.
                await withDeadline(once(signal, 'abort'))
            }
            assert.equal(signal.aborted, true, 'SDK aborts the execution signal')
            await withDeadline(step.closed.promise)
            assert.equal((await withDeadline(turn.result)).stopReason, 'cancelled')
            await expectNoExecutionSlot()
            cleanup.resolve()
            const deadline = Date.now() + 10000
            for (;;) {
                const next = await post('completions', { query: 'Check the released slot' }, 'slot-after-' + mode)
                const text = await next.text()
                if (next.status === 200) { assert.match(text, /event: chat\.final/); break }
                assert.equal(next.status, 503, text)
                assert.ok(Date.now() < deadline, 'the SDK permit was not released after Adapter cleanup')
                await delay(50)
            }
            console.log(`OK: ${mode} cancelled real DSH and released the slot only after cleanup`)
        } finally {
            managedRunner.runManagedTurn = runManagedTurn
            injected.resolve()
            cleanup.resolve()
            step.release.resolve()
            releaseCleanup = undefined
            releaseModel = undefined
        }
    }
    await verifyStreamCancellation('sdk-error')
    await verifyStreamCancellation('client-disconnect')

    async function interrupt(intent, session) {
        const response = await post('interrupt', { intent }, session)
        assert.equal(response.status, 200)
        const body = await response.json()
        assert.equal(body.data.result.intent, intent)
        return body
    }
    async function pauseDuringStep(session) {
        const step = modelGate()
        releaseModel = step.release.resolve
        nextTodoStep = step
        const before = modelRequests.length
        const stream = frames(await post('completions', { query: 'Create a Todo before working' }, session))
        await waitForModel(step)
        let acknowledged = false
        const pause = interrupt('pause', session).finally(() => { acknowledged = true })
        void pause.catch(() => {})
        try {
            await delay(200)
            assert.equal(acknowledged, false, 'pause is acknowledged only after the current step settles')
        } finally { step.release.resolve(); releaseModel = undefined }
        const paused = await until(stream, 'chat.invocation_paused')
        const pauseResult = await pause
        assert.equal(pauseResult.ok, true, JSON.stringify(pauseResult))
        assert.equal(pauseResult.request_id, paused.request_id)
        assert.equal(paused.session_id, session)
        assert.equal(paused.awaiting_user_input, true)
        assert.equal(modelRequests.length, before + 1, 'no next model request while paused')
        return { stream, paused, before }
    }

    const resumed = await pauseDuringStep('pause-resume')
    const heartbeat = await until(resumed.stream, 'keepalive')
    assert.equal(heartbeat.request_id, resumed.paused.request_id)
    assert.equal(modelRequests.length, resumed.before + 1, 'heartbeat left the DSH loop paused')
    assert.equal((await interrupt('resume', 'pause-resume')).ok, true)
    assert.equal((await until(resumed.stream, 'chat.final')).request_id, resumed.paused.request_id)
    assert.equal((await resumed.stream.next()).done, true)
    assert.equal(modelRequests.length, resumed.before + 2)
    console.log('OK: real DSH pauses at a step boundary and resumes the original SSE after a heartbeat')

    const firstStep = modelGate()
    const secondStep = modelGate()
    nextTodoStep = { ...firstStep, holdNext: secondStep }
    releaseModel = () => { firstStep.release.resolve(); secondStep.release.resolve() }
    const beforeSupplement = modelRequests.length
    const supplement = frames(await post('completions', { query: 'Create a Todo before working' }, 'supplement'))
    await waitForModel(firstStep)
    firstStep.release.resolve()
    await waitForModel(secondStep)
    let supplementAck
    try { supplementAck = await interrupt('supplement', 'supplement') }
    finally { secondStep.release.resolve(); releaseModel = undefined }
    assert.equal(supplementAck.ok, true, JSON.stringify(supplementAck))
    const stopped = await until(supplement, 'chat.interrupt_result')
    assert.equal(stopped.intent, 'supplement')
    assert.equal(stopped.success, true)
    assert.equal((await supplement.next()).done, true)
    assert.equal(modelRequests.length, beforeSupplement + 2)
    const protocolPrincipal = { tenantId: 'deployment', subject: 'protocol-client' }
    const bindingBefore = await managedRunner.getManagedSession(protocolPrincipal, 'supplement')
    assert.ok(bindingBefore)

    // Recreate both processes to verify the saved Todo survives a restart before the follow-up.
    await hosted.stop()
    managedRunner = new DshRunner(cfg)
    hosted = startHostedHarness(managedRunner, { host: '127.0.0.1', port: 0, maxConcurrency: 1 })
    await once(hosted.main, 'listening')
    url = 'http://127.0.0.1:' + hosted.main.address().port + '/v1/chat'
    const followup = await invoke({ query: 'Follow-up details for the original Todo' }, 'supplement')
    assert.match(followup, /event: chat.final/)
    assert.deepEqual(await managedRunner.getManagedSession(protocolPrincipal, 'supplement'), bindingBefore)
    const context = JSON.stringify(modelRequests.at(-1).messages)
    assert.match(context, /Create a Todo before working/)
    assert.match(context, /Follow-up details for the original Todo/)
    await hosted.stop()
    hosted = undefined
    const entries = await readdir(path.join(root, 'sessions'), { recursive: true, withFileTypes: true })
    const log = entries.find(entry => entry.isFile() && /^session(?:\.v\d+)?\.jsonl$/.test(entry.name) &&
        path.basename(entry.parentPath) === bindingBefore.acpSessionId)
    assert.ok(log, 'DSH persisted the resumed ACP session')
    const lines = (await readFile(path.join(log.parentPath, log.name), 'utf8')).trim().split('\n').map(JSON.parse)
    const todoWrites = lines.filter(entry => entry.type === 'todo/write')
    assert.deepEqual(todoWrites.map(entry => entry.data.todos), [[todo], [todo]], 'Todo restored into the next DSH turn')
    console.log('OK: real DSH pause/resume with SSE heartbeat and supplement with Todo restored after restart')
} finally {
    releaseModel?.()
    releaseCleanup?.()
    await hosted?.stop()
    await managedRunner?.dispose()
    await runtime?.dispose()
    server.closeAllConnections()
    await new Promise(resolve => server.close(resolve))
    await rm(root, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 })
}
