import type { Server } from 'node:http'
import type { Socket } from 'node:net'
import { EventStoreRunner } from './event-store.js'
import { AgentArtsRuntimeApp, FileProtocolStorage, PingStatus } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { HarnessRunner } from './runner.js'
import { createWsHandler } from './handlers/ws.js'
import { wsRounds } from './handlers/harness-ws.js'
import { harnessInvocation, decodeRequest } from './handlers/harness-http.js'

export function createHarnessApp(runner: HarnessRunner, maxConcurrency: number, management?: Parameters<typeof harnessInvocation>[1],
    dispose = () => runner.dispose()) {
    let starting = true
    let stopped = false
    let nextAttempt = 0
    async function warmup() {
        starting = true
        try { await runner.start() } finally {
            starting = false
            nextAttempt = Date.now() + 5000
        }
    }
    const app = new AgentArtsRuntimeApp({ maxConcurrency, lifespan: {
        onStartup: warmup,
        async onShutdown() {
            stopped = true
            await dispose()
        },
    } })
    app.ping(() => {
        if (runner.ready) return PingStatus.HEALTHY
        if (stopped) return PingStatus.UNHEALTHY
        if (!starting && Date.now() >= nextAttempt) void warmup().catch(() => {})
        return starting ? PingStatus.INITING : PingStatus.UNHEALTHY
    })
    app.entrypoint(harnessInvocation(runner, management))
    app.websocket(createWsHandler(wsRounds(runner), app, decodeRequest))
    return app
}

interface HostedConfig { maxConcurrency: number; port: number; host: string | null }
type Management = Parameters<typeof harnessInvocation>[1]
interface StandaloneListener { server: Server; port: number }

/** Compose the shared runtime before any protocol or listener is started. */
export function prepareHostedHarness(engine: HarnessRunner, config: HostedConfig, management?: Management) {
    const dataPath = process.env.AGENTARTS_EVENT_STORAGE_DIR ?? '.agentarts-events'
    const runner = new EventStoreRunner(engine, new FileProtocolStorage(dataPath))
    let resolveClosed!: () => void
    let rejectClosed!: (error: unknown) => void
    const closed = new Promise<void>((resolve, reject) => { resolveClosed = resolve; rejectClosed = reject })
    void closed.catch(() => {})
    const app = createHarnessApp(runner, config.maxConcurrency, management, async () => {
        try { await runner.dispose(); resolveClosed() }
        catch (error) { rejectClosed(error); throw error }
    })
    let main: Server | undefined
    let standaloneServer: Server | undefined
    const sockets = new Set<Socket>()
    function trackConnections(server: Server) {
        server.on('connection', socket => {
            sockets.add(socket)
            socket.once('close', () => sockets.delete(socket))
        })
    }
    let shutdown: Promise<void> | undefined

    function listen(standalone?: StandaloneListener) {
        if (main || shutdown) throw new Error('The AgentArts HTTP listener has already started or stopped')
        main = app.run(config.host, config.port)
        trackConnections(main)
        if (standalone) {
            standaloneServer = standalone.server
            trackConnections(standaloneServer)
            standaloneServer.listen(standalone.port, config.host ?? '127.0.0.1')
        }
        return main
    }
    function stop() {
        return shutdown ??= (async () => {
            if (!main) {
                try { await app.shutdown() } finally { await runner.dispose() }
                return
            }
            main.close()
            standaloneServer?.close()
            for (const socket of sockets) socket.destroy()
            // The SDK closes its protocol engines before calling lifespan.onShutdown.
            await closed
        })()
    }
    return { app, runner, listen, stop }
}
