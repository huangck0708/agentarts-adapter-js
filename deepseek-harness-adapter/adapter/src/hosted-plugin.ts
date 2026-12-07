import { loadDotEnv } from '@agentarts/harness-dsh-runtime'
import { loadHostedDshConfig } from './acp-config.js'
import { DshRunner } from './dsh.js'
import { prepareHostedHarness } from './hosted.js'
import { createProtocolOptions, type ProtocolOptions } from './protocol-options.js'

interface HostContext {
    get(name: 'appReady'): { onReady(listener: () => void): () => void }
    effect(setup: () => () => Promise<void>, name: string): void
    provide(name: 'agentArtsHost', host: {
        app: ReturnType<typeof prepareHostedHarness>['app']
        port: number
        protocolOptions(): ProtocolOptions
    }): void
}

export const name = 'agentarts-host'
export const inject = ['appReady']

export async function apply(ctx: HostContext) {
    loadDotEnv(process.env.DSH_ENV_FILE)
    const config = await loadHostedDshConfig()
    const dsh = new DshRunner(config)
    const hosted = prepareHostedHarness(dsh, config, (action, body, context) => dsh.manage(action, body, context))
    let protocolOptions: ProtocolOptions | undefined

    // Publish the app before listening so enabled protocol rows can register during boot.
    ctx.effect(() => {
        const cancel = ctx.get('appReady').onReady(() => hosted.listen())
        return async () => {
            cancel()
            await hosted.stop()
        }
    }, 'agentarts.http')
    ctx.provide('agentArtsHost', {
        app: hosted.app,
        port: config.port,
        protocolOptions: () => protocolOptions ??= createProtocolOptions(hosted.runner, process.env),
    })
}
