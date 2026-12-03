const features = ['stream', 'tools', 'checkpoint', 'persistence'] as const

export type CloudPerformanceFeature = typeof features[number]

/** Select optional DSH bundles in a consistent order across profile preparation and launch. */
export function readCloudPerformance(env: NodeJS.ProcessEnv): readonly CloudPerformanceFeature[] {
    const requested = (env.DSH_CLOUD_PERF ?? '').split(',').map(item => item.trim()).filter(Boolean)
    const selection = features.filter(feature => requested.includes(feature))
    const unknown = requested.find(item => !selection.some(feature => feature === item))
    if (unknown !== undefined) throw new Error(`DSH_CLOUD_PERF: unknown feature ${JSON.stringify(unknown)}`)
    return selection
}
