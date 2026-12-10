/** Exercise the installed SDK and compiled production entry point through real transports. */
import assert from 'node:assert/strict'
import { spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { createServer } from 'node:net'
import { createServer as createHttpServer, request } from 'node:http'
import { tmpdir } from 'node:os'
import { join, resolve } from 'node:path'
import { randomUUID } from 'node:crypto'
import { setTimeout as sleep } from 'node:timers/promises'
import { fileURLToPath } from 'node:url'
import { materializeHostedProfile } from '../adapter/dist/hosted-profile.js'

const local = path => fileURLToPath(new URL(path, import.meta.url))
const [mode, dshBin, ...rest] = process.argv.slice(2)
assert.ok(mode === undefined || (mode === '--hosted-profile' && dshBin && !rest.length),
    'Usage: node scripts/smoke.mjs [--hosted-profile /path/to/dsh/lib/bin.js]')
async function port() {
    const server = createServer().listen(0, '127.0.0.1')
    await once(server, 'listening')
    const value = server.address().port
    await new Promise(resolve => server.close(resolve))
    return value
}
const dir = await mkdtemp(join(tmpdir(), 'agentarts-smoke-'))
const main = await port()
const base = 'http://127.0.0.1:' + main
const prefix = '/runtimes/managed-smoke/invocations'
const gateway = createHttpServer((incoming, outgoing) => {
    if (!incoming.url?.startsWith(prefix + '/')) return outgoing.writeHead(404).end()
    const upstream = request(base + incoming.url.slice(prefix.length), {
        method: incoming.method, headers: incoming.headers,
    }, response => {
        outgoing.writeHead(response.statusCode, response.headers)
        response.pipe(outgoing)
    })
    upstream.on('error', () => outgoing.destroy())
    outgoing.on('close', () => upstream.destroy())
    incoming.pipe(upstream)
})
gateway.listen(0, '127.0.0.1')
await once(gateway, 'listening')
const rpc = 'http://127.0.0.1:' + gateway.address().port + prefix
const token = randomUUID()
const headers = { authorization: 'Bearer ' + token, 'content-type': 'application/json', 'x-hw-agentarts-session-id': 'rounds' }
const post = (url, body, extra = {}) => fetch(url, { method: 'POST', headers: { ...headers, ...extra },
    body: JSON.stringify(body), signal: AbortSignal.timeout(15000) })
if (dshBin) materializeHostedProfile(dir)
const args = dshBin ? [resolve(dshBin), '--profile', 'agentarts'] : [local('../adapter/dist/main.js')]
const child = spawn(process.execPath, args, {
    cwd: dir, env: { ...process.env, AGENT_RUNTIME_TYPE: 'DSH', AGENT_SERVER_HOST: '127.0.0.1',
        AGENTRUN_MAX_CONCURRENCY: '2', AGENT_SERVER_PORT: String(main), DSH_AGENT_CWD: dir, AGENTRUN_DIR: dir,
        ...(dshBin ? { DSH_HOME: dir } : {}),
        AGENTARTS_PROTOCOL_TOKEN: token, AGENTARTS_PROTOCOL_PUBLIC_ORIGIN: rpc,
        AGENTARTS_PROTOCOL_STORAGE_DIR: dir, AGENTARTS_EVENT_STORAGE_DIR: dir,
        DSH_ACP_COMMAND: process.execPath, DSH_ACP_ARGS: JSON.stringify(local('../runtime/test/fixtures/fake-acp.mjs').replaceAll('\\', '/')),
    }, stdio: ['ignore', 'pipe', 'pipe'],
})
let logs = ''
for (const pipe of [child.stdout, child.stderr]) pipe.on('data', data => { logs = (logs + data).slice(-4000) })
const exited = once(child, 'exit')
let ws
try {
    const deadline = Date.now() + 25000
    let lastPing
    for (;;) {
        lastPing = await fetch(rpc + '/ping').then(r => r.json()).catch(error => String(error.cause ?? error))
        if (lastPing?.status === 'Healthy') break
        if (Date.now() >= deadline || child.exitCode !== null) throw new Error(`Readiness failed (${JSON.stringify(lastPing)}): ${logs}`)
        await sleep(100)
    }
    const idHeader = 'x-hw-agentarts-session-id'
    assert.equal((await post(base + '/invocations', {})).status, 404)
    assert.equal((await fetch(base + '/invocations', { method: 'POST', body: '{' })).status, 404)
    assert.equal((await fetch(base + '/invocations')).status, 404)
    const completions = rpc + '/v1/chat/completions'
    const bad = await post(completions, { prompt: 'legacy body' })
    assert.equal(bad.status, 400)
    assert.match(await (await post(completions, { query: 'hello' })).text(), /event: chat.final/)
    const question = await post(completions, { query: 'permission' }, { [idHeader]: 'approval' })
    const questionSse = await question.text()
    assert.doesNotMatch(questionSse, /event: chat.final/)
    const questionData = questionSse.match(/event: chat.ask_user_question\ndata: (.+)/)
    assert.ok(questionData, questionSse)
    const { request_id, source } = JSON.parse(questionData[1])
    const answer = { request_id, status: 'answered', source, answers: [{ selected_options: ['Reject'] }] }
    const resumed = await post(completions, answer, { [idHeader]: 'approval' })
    assert.match(await resumed.text(), /event: chat.final/)
    const history = await fetch(rpc + '/v1/chat/history?page_idx=1', { headers: { ...headers, [idHeader]: 'approval' } })
    const historySse = await history.text()
    assert.match(historySse, /"event_type":"chat.ask_user_question"/)
    assert.match(historySse, /"status":"done"/)
    const controller = new AbortController()
    const hanging = await fetch(completions, { method: 'POST', headers: { ...headers, [idHeader]: 'disconnect' },
        body: JSON.stringify({ query: 'hang' }), signal: controller.signal })
    const reader = hanging.body.getReader()
    assert.equal((await reader.read()).done, false)
    controller.abort()
    let following
    for (let retry = 0; retry < 20; retry++) {
        following = await post(completions, { query: 'next' }, { [idHeader]: 'disconnect' })
        if (following.status !== 409) break
        await following.text()
        await sleep(100)
    }
    assert.match(await following.text(), /event: chat.final/)
    ws = new WebSocket(base.replace('http:', 'ws:') + '/ws')
    await once(ws, 'open', { signal: AbortSignal.timeout(5000) })
    const end = new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error('WS terminal missing')), 5000)
        ws.addEventListener('message', event => {
            const frame = JSON.parse(event.data)
            if (frame.type === 'error' || frame.type === 'final') { clearTimeout(timer); resolve(frame) }
        })
    })
    ws.send(JSON.stringify({ sessionId: 'rounds', prompt: 'again' }))
    assert.equal((await end).text, 'Hello')
    ws.close()
    const card = await fetch(rpc + '/.well-known/agent-card.json', { headers })
    assert.equal(card.status, 200)
    assert.deepEqual((await card.json()).supportedInterfaces.map(entry => entry.url), [rpc + '/a2a', rpc + '/a2a/rest'])
    const response = await post(rpc + '/a2a', { jsonrpc: '2.0', id: 1, method: 'SendMessage',
        params: { message: { messageId: 'm1', role: 'ROLE_USER', parts: [{ text: 'hi' }] },
            configuration: { returnImmediately: false } } }, { 'a2a-version': '1.0' })
    const body = await response.json()
    assert.match(JSON.stringify(body.result ?? body), /Hello/, JSON.stringify(body))
    const task = async (method, params) => {
        const response = await post(rpc + '/a2a', { jsonrpc: '2.0', id: 2, method, params }, { 'a2a-version': '1.0' })
        const reply = await response.json()
        assert.ok(reply.result, JSON.stringify(reply))
        return reply.result
    }
    const pending = await task('SendMessage', { message: { messageId: 'm2', role: 'ROLE_USER', parts: [{ text: 'hang' }] },
        configuration: { returnImmediately: true } })
    const taskId = pending.task?.id ?? pending.id
    assert.ok(taskId)
    assert.equal((await fetch(rpc + '/a2a/rest/tasks/' + taskId, { headers: { ...headers, 'a2a-version': '1.0' } })).status, 200)
    const subscriber = new AbortController()
    const subscription = await fetch(rpc + '/a2a', { method: 'POST',
        headers: { ...headers, 'a2a-version': '1.0', accept: 'text/event-stream' },
        body: JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'SubscribeToTask', params: { id: taskId } }),
        signal: AbortSignal.any([subscriber.signal, AbortSignal.timeout(5000)]) })
    assert.match(subscription.headers.get('content-type') ?? '', /text\/event-stream/)
    await subscription.body.getReader().read()
    subscriber.abort()
    const stillRunning = await task('GetTask', { id: taskId })
    assert.match(JSON.stringify(stillRunning), /WORKING/i)
    const heldResponse = await post(completions, { query: 'hang' }, { [idHeader]: 'capacity' })
    assert.equal((await (await fetch(base + '/ping')).json()).status, 'HealthyBusy')
    assert.equal((await post(completions, { query: 'probe' })).status, 503)
    const interrupted = await post(rpc + '/v1/chat/interrupt', { intent: 'cancel' }, { [idHeader]: 'capacity' })
    assert.equal((await interrupted.json()).ok, true)
    assert.match(await heldResponse.text(), /event: chat.interrupt_result/)
    const cancelled = await task('CancelTask', { id: taskId })
    assert.match(JSON.stringify(cancelled), /CANCEL[L]?ED/i)
    const agui = await post(rpc + '/ag-ui', { threadId: 'thread', runId: 'r1',
        messages: [{ id: 'u', role: 'user', content: 'hi' }] })
    const events = await agui.text()
    assert.match(events, /TEXT_MESSAGE_CONTENT/)
    assert.match(events, /TOOL_CALL_RESULT/)
    assert.match(events, /RUN_FINISHED/)
    assert.doesNotMatch(events, /RUN_ERROR/)
    console.log('OK: PREFIX_MATCH ping, Managed Chat approval/history/interrupt, WS, A2A and AG-UI')
} catch (error) {
    console.error(logs)
    throw error
} finally {
    ws?.close()
    child.kill()
    await exited
    gateway.closeAllConnections()
    await new Promise(resolve => gateway.close(resolve))
    await rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 })
}
