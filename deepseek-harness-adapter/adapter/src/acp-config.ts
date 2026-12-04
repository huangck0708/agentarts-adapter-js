import { loadConfig, parseAcpChildEnv, RuntimeError, type RuntimeConfig } from '@agentarts/harness-dsh-runtime'
import { buildChildEnv, loadAdapterConfig } from './config.js'
import {
    needsDeploymentCredentials, resolveCredentials, resolveRegion, SdkCredentialProvider,
    waitForCredentialSetup, type CredentialProvider, type ResolvedCredentials,
} from './credential.js'
import { ADAPTER_ENV } from './adapter-env.js'
import type { AdapterConfig } from './types.js'

export interface HostedDshConfig extends RuntimeConfig {
    prepareCredentials?: (workloadAccessToken: string, signal: AbortSignal) =>
        Promise<Pick<RuntimeConfig, 'acpEnv' | 'deployedMcpServers'>>
}

/** Prepare the DSH-specific deployment config before assembling the shared protocol adapter. */
export async function loadHostedDshConfig(
    env: NodeJS.ProcessEnv = process.env,
    provider: CredentialProvider = SdkCredentialProvider.fromRegion(resolveRegion(env)),
): Promise<HostedDshConfig> {
    const configFile = env.AGENTRUN_CONFIG_FILE || env.AGENT_METADATA_FILE
    if (!configFile && !env.agent_metadata && !env.AGENT_METADATA) return loadConfig(env)

    const childEnvOverrides = parseAcpChildEnv(env.DSH_ACP_CHILD_ENV)
    const config = loadAdapterConfig({ env })

    const runtimeConfig = buildRuntimeConfig(config, env, childEnvOverrides)
    if (!needsDeploymentCredentials(config)) return runtimeConfig
    const timeoutMs = env[ADAPTER_ENV.dshTimeoutMs] ? config.dsh.timeoutMs : 10_000

    return {
        ...runtimeConfig,
        async prepareCredentials(workloadAccessToken, signal) {
            const credentials = await resolveDeploymentCredentials(config, provider, workloadAccessToken, signal, timeoutMs)
            const { acpEnv, deployedMcpServers } = buildRuntimeConfig(config, env, childEnvOverrides, credentials)
            return { acpEnv, deployedMcpServers }
        },
    }
}

function buildRuntimeConfig(config: AdapterConfig, env: NodeJS.ProcessEnv,
    childEnvOverrides: Record<string, string>, credentials?: ResolvedCredentials): RuntimeConfig {
    const childEnv = buildChildEnv(config, env, credentials)
    childEnv.agent_metadata = JSON.stringify({
        skills: config.skills,
        skills_config: config.metadata.skills_config,
        user_bucket: config.metadata.user_bucket,
    })
    if (config.allowedTools !== null) {
        childEnv.AGENTARTS_ALLOWED_TOOLS = JSON.stringify(config.allowedTools)
    }

    const deployedServers = config.mcps.map(mcp => ({
        name: mcp.serverName,
        type: 'http',
        url: mcp.endpoint,
        headers: Object.entries(credentials?.mcpHeaders[mcp.serverName] ?? mcp.headers)
            .map(([name, value]) => ({ name, value })),
    }))
    const model = config.metadata.model_config as { name?: string; base_url?: string } | undefined
    const modelName = typeof model?.name === 'string' ? model.name : undefined
    // The profile embeds the normalized AgentArts endpoint. The legacy provider still reads its own base URL.
    const legacyBaseUrl = env.DEEPSEEK_BASE_URL || model?.base_url
    if (typeof legacyBaseUrl === 'string' && legacyBaseUrl) childEnv.DEEPSEEK_BASE_URL = legacyBaseUrl
    return loadConfig({
        ...env,
        agent_metadata: JSON.stringify({ mcp_gateway_config: config.metadata.mcp_gateway_config }),
        DSH_ACP_MODEL: env.DSH_ACP_MODEL || modelName,
        DSH_AGENT_CWD: env.DSH_AGENT_CWD || env.DSH_ACP_CWD || env.AGENTRUN_DSH_CWD,
        DSH_SYSTEM_PROMPT: env.DSH_SYSTEM_PROMPT || config.systemPrompt,
        DSH_ACP_CHILD_ENV: JSON.stringify({ ...childEnv, ...childEnvOverrides }),
        AGENTRUN_ACP_MCP_SERVERS: env.AGENTRUN_ACP_MCP_SERVERS || JSON.stringify(deployedServers),
    })
}

async function resolveDeploymentCredentials(config: AdapterConfig, provider: CredentialProvider,
    workloadAccessToken: string, shutdown: AbortSignal, timeoutMs: number): Promise<ResolvedCredentials> {
    const deadline = AbortSignal.timeout(timeoutMs)
    const signal = AbortSignal.any([shutdown, deadline])
    try {
        return await waitForCredentialSetup(resolveCredentials(config, provider, workloadAccessToken, signal), signal)
    } catch (cause) {
        if (shutdown.aborted) throw shutdown.reason
        if (deadline.aborted) {
            throw new RuntimeError('Agent Identity credential resolution timed out', {
                code: 'credential_resolution_timeout', statusCode: 504, cause,
            })
        }
        throw new RuntimeError('Agent Identity could not resolve deployment credentials', {
            code: 'credential_resolution_failed', statusCode: 502, cause,
        })
    }
}
