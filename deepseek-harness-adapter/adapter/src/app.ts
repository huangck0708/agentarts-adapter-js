import { mountHostedA2a } from '@agentarts/dsh-agentarts-a2a'
import { createAguiProtocol } from '@agentarts/dsh-agentarts-agui'
import type { AgentArtsRuntimeApp } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { prepareHostedHarness } from './hosted.js'
import { createProtocolOptions } from './protocol-options.js'
import type { HarnessRunner } from './runner.js'
export { createHarnessApp } from './hosted.js'

type HostedConfig = Parameters<typeof prepareHostedHarness>[1]

function configureStandaloneProtocols(app: AgentArtsRuntimeApp, runner: HarnessRunner, mainPort: number) {
    const env = process.env
    if (!env.AGENTARTS_PROTOCOL_TOKEN && !env.AGENTARTS_PROTOCOL_PUBLIC_ORIGIN && !env.AGENTARTS_PROTOCOL_STORAGE_DIR) return
    const options = createProtocolOptions(runner, env)
    const publicBase = env.AGENTARTS_PROTOCOL_PUBLIC_ORIGIN || 'http://127.0.0.1:' + mainPort
    app.use(createAguiProtocol(options))
    mountHostedA2a(app, options, publicBase)
}

export function startHostedHarness(engine: HarnessRunner, config: HostedConfig) {
    const hosted = prepareHostedHarness(engine, config)
    configureStandaloneProtocols(hosted.app, hosted.runner, config.port)
    const main = hosted.listen()
    const stop = () => {
        process.off('SIGTERM', onSignal)
        process.off('SIGINT', onSignal)
        return hosted.stop()
    }
    const onSignal = () => { void stop().catch(error => { console.error(error); process.exitCode = 1 }) }
    process.once('SIGTERM', onSignal)
    process.once('SIGINT', onSignal)
    return { app: hosted.app, main, stop }
}
