import type { RuntimeEvent } from '@agentarts/harness-dsh-runtime'

export type UsageCounts = { input_tokens: number; output_tokens: number; total_tokens: number; cache_tokens?: number }
type ModelUsage = Extract<RuntimeEvent, { type: 'model_usage' }>

const isCount = (value: unknown): value is number =>
    typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 && value <= 1_000_000

export function countsFor({ usage }: ModelUsage): UsageCounts | undefined {
    if (!usage || !isCount(usage.inputTokens) || !isCount(usage.outputTokens)) return
    const cacheRead = isCount(usage.cacheReadTokens) ? usage.cacheReadTokens : undefined
    // DSH counts uncached inputs, cache reads, and writes separately.
    const input = usage.inputTokens + (cacheRead ?? 0) + (isCount(usage.cacheWriteTokens) ? usage.cacheWriteTokens : 0)
    const total = input + usage.outputTokens
    if (!isCount(total)) return
    return { input_tokens: input, output_tokens: usage.outputTokens, total_tokens: total,
        ...(cacheRead === undefined ? {} : { cache_tokens: cacheRead }) }
}

export function summarizeUsage(samples: UsageCounts[]) {
    if (!samples.length) return
    const total = samples.reduce<Required<UsageCounts>>((sum, next) => ({
        input_tokens: sum.input_tokens + next.input_tokens,
        output_tokens: sum.output_tokens + next.output_tokens,
        total_tokens: sum.total_tokens + next.total_tokens,
        cache_tokens: (sum.cache_tokens ?? 0) + (next.cache_tokens ?? 0),
    }), { input_tokens: 0, output_tokens: 0, total_tokens: 0, cache_tokens: 0 })
    if (!isCount(total.total_tokens)) return
    // Aggregate cache rate requires cache counts for every measured call.
    if (samples.some(sample => sample.cache_tokens === undefined)) {
        const { cache_tokens: _cache, ...counts } = total
        return counts
    }
    return { ...total, cache_hit_rate: (total.input_tokens ? total.cache_tokens / total.input_tokens * 100 : 0).toFixed(2) + '%' }
}

export function metadataFor(event: ModelUsage, counts: UsageCounts) {
    if (typeof event.model !== 'string' || event.latency === undefined || event.firstToken === undefined) return
    const usage = event.usage
    const latency = Math.min(600_000, event.latency)
    const firstToken = Math.min(latency, event.firstToken)
    const hasCache = counts.cache_tokens !== undefined || isCount(usage.cacheWriteTokens)
    return {
        usage_metadata: {
            ...counts, model_name: event.model.slice(0, 128), total_latency: latency,
            ...(event.resultType === 'answer' ? { code: 0, err_msg: '' } : {}),
            ...(hasCache ? { cache_source: 'provider_usage' as const, cache_authoritative: true,
                cache_status: 'observed' as const, cache_miss_tokens: usage.inputTokens } : {}),
            ...(isCount(usage.cacheReadTokens) ? { cache_read_tokens: usage.cacheReadTokens } : {}),
            ...(isCount(usage.cacheWriteTokens) ? { cache_write_tokens: usage.cacheWriteTokens } : {}),
            ...(isCount(usage.reasoningTokens) ? { reasoning_tokens: usage.reasoningTokens } : {}),
        },
        total_latency_ms: latency, ttft_ms: firstToken,
        tpot_ms: counts.output_tokens > 1 ? (latency - firstToken) / (counts.output_tokens - 1) : 0,
        result_type: event.resultType,
    }
}
