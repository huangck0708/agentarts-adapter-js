import { AgentArtsRuntimeApp } from '@huaweicloud/agentarts-sdk'
import type { Scheduler } from '../src/scheduler/index.js'
import { normalizeRequest } from '../src/request.js'
import { createInvocationHandler } from './fixtures/headless-http.js'
import { createWsHandler } from '../src/handlers/ws.js'

export function parseMaxConcurrency(raw: string | undefined): number {
    const value = Number(raw)
    return Number.isInteger(value) && value > 0 ? value : 15
}

export function createApp(scheduler: Scheduler, maxConcurrency?: number): AgentArtsRuntimeApp {
    const limit = maxConcurrency ?? parseMaxConcurrency(process.env.AGENTRUN_MAX_CONCURRENCY)
    const app = new AgentArtsRuntimeApp({ maxConcurrency: limit })
    app.entrypoint(createInvocationHandler(scheduler))
    app.websocket(createWsHandler(scheduler, app, normalizeRequest))
    return app
}
