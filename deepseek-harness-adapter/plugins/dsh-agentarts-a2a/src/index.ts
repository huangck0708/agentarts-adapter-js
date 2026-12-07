import * as sdk from '@huaweicloud/agentarts-protocol-a2a'
import type { AgentArtsRuntimeApp } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import type { ExecuteProtocolTurn, ProtocolContext } from '@agentarts/harness-dsh-shared'

type A2aOptions = Omit<Parameters<typeof sdk.createA2aService>[0], 'runtime'>
type ProtocolOptions = Pick<A2aOptions, 'authenticate' | 'storage' | 'allowedOrigins'> & { executeTurn: ExecuteProtocolTurn }
interface AgentArtsHost {
    app: AgentArtsRuntimeApp
    port: number
    protocolOptions(): ProtocolOptions
}

export const name = 'dsh-agentarts-a2a'
export const inject = ['agentArtsHost']

export function apply(ctx: ProtocolContext<AgentArtsHost>, config: { maxRequests?: number } = {}) {
    const host = ctx.get('agentArtsHost')
    const origin = new URL(process.env.AGENTARTS_PROTOCOL_PUBLIC_ORIGIN ?? `http://127.0.0.1:${host.port}`).origin
    ctx.effect(() => {
        const registration = sdk.mountA2aHttp(host.app, a2aOptions(host.protocolOptions(), origin, config.maxRequests))
        return () => registration.dispose()
    }, 'agentarts.a2a')
}

function a2aOptions({ executeTurn, ...options }: ProtocolOptions, origin: string, maxRequests?: number): A2aOptions {
    return {
        ...options,
        maxRequests,
        agentCard: sdk.AgentCard.fromJSON({ name: 'AgentArts Harness', description: 'Managed harness text agent', version: '1.0',
            supportedInterfaces: [{ url: origin + '/a2a', protocolBinding: 'JSONRPC', protocolVersion: '1.0' },
                { url: origin + '/a2a/rest', protocolBinding: 'HTTP+JSON', protocolVersion: '1.0' }],
            defaultInputModes: ['text/plain'], defaultOutputModes: ['text/plain'], skills: [],
            securitySchemes: { bearer: { httpAuthSecurityScheme: { scheme: 'bearer' } } },
            securityRequirements: [{ schemes: { bearer: { list: [] } } }],
        }),
        async execute(message, ctx) {
            const prompt = message.parts.map(part => {
                if (part.content?.$case !== 'text') throw new Error('Only text input is supported')
                return part.content.value
            }).join('\n')
            let text = '', published: string | undefined
            const publish = async (value: string) => {
                await ctx.emitArtifact(sdk.Artifact.fromJSON({ artifactId: 'answer', parts: [{ text: value, mediaType: 'text/plain' }] }))
                published = value
            }
            const result = await executeTurn(ctx.principal, ctx.task.contextId, prompt, ctx.signal, async e => {
                if (e.type === 'text_delta' && e.channel === 'message') {
                    text += String(e.delta)
                    if (published === undefined || text.length - published.length >= 4096) await publish(text)
                } else if (e.type === 'text_correction' && e.channel === 'message') {
                    text = String(e.text)
                }
            })
            if (!ctx.signal.aborted && published !== result.output) await publish(result.output)
        },
    }
}

export function createStandaloneA2aService(app: AgentArtsRuntimeApp, options: ProtocolOptions, origin: string) {
    return sdk.createA2aService({ ...a2aOptions(options, origin), runtime: app })
}
