import { pathToFileURL } from 'node:url'
import { startHostedHarness } from './app.js'
export { createHarnessApp, startHostedHarness } from './app.js'
export type { HarnessRunner, HarnessTurn, HarnessRequest, HarnessEvent, HarnessResult } from './runner.js'
import { DshRunner } from './dsh.js'
import { loadDotEnv } from '@agentarts/harness-dsh-runtime'
import { loadHostedDshConfig } from './acp-config.js'


export async function startAdapter() {
    loadDotEnv(process.env.DSH_ENV_FILE)
    const runtimeType = process.env.AGENT_RUNTIME_TYPE || 'DSH'
    if (runtimeType !== 'DSH') {
        throw new Error(`Unsupported harness type: ${runtimeType}. Expected DSH (ACP).`)
    }
    const config = await loadHostedDshConfig()
    startHostedHarness(new DshRunner(config), config)
}

// 仅直接运行时启动服务；被测试导入时不启动
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    await startAdapter()
}
