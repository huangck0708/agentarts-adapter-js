import { createServer } from 'node:http'
import { createStandaloneA2aService } from '@agentarts/dsh-agentarts-a2a'
import { createAguiProtocol } from '@agentarts/dsh-agentarts-agui'
import type { AgentArtsRuntimeApp } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { prepareHostedHarness } from './hosted.js'
import { createProtocolOptions } from './protocol-options.js'
import type { HarnessRunner } from './runner.js'
export { createHarnessApp } from './hosted.js'

type HostedConfig = Parameters<typeof prepareHostedHarness>[1]
type Management = Parameters<typeof prepareHostedHarness>[2]

function configureStandaloneProtocols(app: AgentArtsRuntimeApp, runner: HarnessRunner, mainPort: number) {
    const env = process.env
    if (!env.AGENTARTS_PROTOCOL_TOKEN && !env.AGENTARTS_PROTOCOL_PUBLIC_ORIGIN && !env.A2A_PORT && !env.AGENTARTS_PROTOCOL_STORAGE_DIR) return
    const options = createProtocolOptions(runner, env)
    const port = Number(env.A2A_PORT ?? 8001)
    if (!Number.isInteger(port) || port < 1 || port > 65535 || port === mainPort) throw new Error('Invalid or conflicting A2A_PORT')
    const origin = new URL(env.AGENTARTS_PROTOCOL_PUBLIC_ORIGIN ?? 'http://127.0.0.1:' + port).origin
    app.use(createAguiProtocol(options))
    const service = createStandaloneA2aService(app, options, origin)
    return { server: createServer(service.http), port }
}

/** Existing standalone entry point, with A2A on its own port. */
export function startHostedHarness(engine: HarnessRunner, config: HostedConfig, management?: Management) {
    const hosted = prepareHostedHarness(engine, config, management)
    const a2a = configureStandaloneProtocols(hosted.app, hosted.runner, config.port)
    const main = hosted.listen(a2a)
    const stop = () => {
        process.off('SIGTERM', onSignal)
        process.off('SIGINT', onSignal)
        return hosted.stop()
    }
    const onSignal = () => { void stop().catch(error => { console.error(error); process.exitCode = 1 }) }
    process.once('SIGTERM', onSignal)
    process.once('SIGINT', onSignal)
    return { app: hosted.app, main, a2a: a2a?.server, stop }
}
