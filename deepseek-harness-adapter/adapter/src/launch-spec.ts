import {
    ENV_SESSION_ID, ENV_EVENT_ID, ENV_ATTEMPT, ENV_RECALL_RESULT, readInstrumentationChildEnv,
    MODEL_API_KEY_ENV, readCloudPerformance, type LaunchSpec, type RoundRequest,
} from '@agentarts/harness-dsh-shared'
import { createHash, randomUUID } from 'node:crypto'
import { linkSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { buildChildEnv, loadAdapterConfig } from './config.js'
import { headlessFrames } from './headless-frames.js'

/** 精确白名单；DataLake 端点凭证变量名待确认后补充 */
const PASSTHROUGH = [
    'DSH_HOME', 'PATH', 'HOME', 'NODE_ENV', 'TZ', 'LANG',
    'DEEPSEEK_API_KEY', 'DEEPSEEK_BASE_URL',
]

/**
 * 最小可运行版 LaunchSpec，白名单与凭证逻辑后续扩充，
 * 此处保证适配器独立可运行。不全量继承 Adapter 环境——召回凭证不进子进程。
 * 前缀放行仅 AGENTRUN_*；MCP 只放行端点变量 MCP_*_URL，凭证类变量一律过滤。
 */
export function buildLaunchSpec(req: RoundRequest, recallResult: string): LaunchSpec {
    const env: Record<string, string> = {}
    for (const [key, value] of Object.entries(process.env)) {
        if (value === undefined) continue
        if (PASSTHROUGH.includes(key)
            || key.startsWith('AGENTRUN_')
            || (key.startsWith('MCP_') && key.endsWith('_URL'))) {
            env[key] = value
        }
    }
    // Observation config goes to the child with the plugin's canonical lower-case names.
    Object.assign(env, readInstrumentationChildEnv(process.env))
    env[ENV_SESSION_ID] = req.sessionId
    env[ENV_EVENT_ID] = req.eventId
    env[ENV_ATTEMPT] = String(req.attempt)
    env[ENV_RECALL_RESULT] = recallResult
    if (process.env.AGENT_RUNTIME_TYPE === 'DSH_HEADLESS' && readCloudPerformance(process.env).length > 0) {
        return nativeHeadlessSpec(req, env)
    }
    return { command: 'dsh', args: ['--profile', 'agentrun', '-'], env, encodeStdin: (t) => t }
}

/** The official Headless CLI allocates its own Session ID on the first successfully completed turn. */
function nativeHeadlessSpec(req: RoundRequest, env: Record<string, string>): LaunchSpec {
    const config = loadAdapterConfig()
    Object.assign(env, buildChildEnv(config))
    if (!env[MODEL_API_KEY_ENV] && env.DEEPSEEK_API_KEY) env[MODEL_API_KEY_ENV] = env.DEEPSEEK_API_KEY
    env.agent_metadata = JSON.stringify({
        skills: config.skills,
        skills_config: config.metadata.skills_config,
        user_bucket: config.metadata.user_bucket,
    })
    if (config.allowedTools !== null) env.AGENTARTS_ALLOWED_TOOLS = JSON.stringify(config.allowedTools)
    const directory = join(config.dsh.dshHome, 'agentarts-headless-sessions')
    const key = createHash('sha256').update(req.sessionId).digest('hex')
    const path = join(directory, key)
    let resume: string | undefined
    try {
        resume = readFileSync(path, 'utf8').trim()
        if (!resume) throw new Error('empty Headless session mapping')
    } catch (error) {
        if (!(error instanceof Error) || !('code' in error) || error.code !== 'ENOENT') throw error
    }
    const args = [...config.dsh.args, '--profile', config.dsh.profile,
        ...config.dsh.patches.flatMap(patch => ['--patch', patch]), '--json']
    if (resume !== undefined) args.push('--session-id', resume)
    args.push('-')
    return {
        command: config.dsh.command,
        args,
        cwd: resolve(process.env.DSH_AGENT_CWD ?? config.dsh.cwd),
        env,
        encodeStdin: task => task,
        decodeStdout: headlessFrames(req.sessionId),
        confirmFinal(final) {
            if (resume !== undefined && final.sessionId !== resume) throw new Error('unexpected Headless Session ID')
            if (resume === undefined) {
                mkdirSync(directory, { recursive: true, mode: 0o700 })
                const staging = `${path}.${randomUUID()}.tmp`
                try {
                    writeFileSync(staging, `${final.sessionId}\n`, { flag: 'wx', mode: 0o600, flush: true })
                    linkSync(staging, path)
                } finally {
                    rmSync(staging, { force: true })
                }
            }
            return { ...final, sessionId: req.sessionId }
        },
    }
}
