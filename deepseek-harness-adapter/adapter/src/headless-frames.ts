import { parseFrame, type ParseResult } from '@agentarts/harness-dsh-shared'

/** Project the official Headless stream onto the Adapter's driver frame format. */
export function headlessFrames(sessionId: string): (line: string) => ParseResult {
    let dshSession: string | undefined
    let step = 0
    const previews = new Map<string, Set<string>>()

    return (line) => {
        const ignored: ParseResult = { ok: false, reason: 'empty', line }
        const invalid: ParseResult = { ok: false, reason: 'invalid', line }
        if (!line.trim()) return ignored
        let value: Record<string, unknown>
        try {
            const frame: unknown = JSON.parse(line)
            if (typeof frame !== 'object' || frame === null || Array.isArray(frame)) return invalid
            value = frame as Record<string, unknown>
        } catch {
            return invalid
        }
        switch (value.type) {
            case 'session':
                if (typeof value.sessionId !== 'string' || typeof value.cwd !== 'string') return invalid
                dshSession = value.sessionId
                return { ok: true, frame: { type: 'session', sessionId, cwd: value.cwd } }
            case 'status':
                if (value.phase === 'step_start') {
                    step += 1
                    previews.clear()
                }
                return parseFrame(line)
            case 'text_delta':
            case 'reasoning_delta': {
                if (dshSession === undefined || value.sessionId !== dshSession) return ignored
                if (typeof value.attemptId !== 'string' || typeof value.revision !== 'number' ||
                    typeof value.text !== 'string') return invalid
                const kind = value.type === 'text_delta' ? 'text' : 'reasoning'
                const channels = previews.get(value.attemptId) ?? new Set<string>()
                channels.add(kind)
                previews.set(value.attemptId, channels)
                return { ok: true, frame: { type: 'delta', kind, text: value.text,
                    attemptId: value.attemptId, revision: value.revision } }
            }
            case 'attempt_reset':
                if (dshSession === undefined || value.sessionId !== dshSession) return ignored
                if (typeof value.attemptId !== 'string' || typeof value.revision !== 'number' ||
                    typeof value.reason !== 'string') return invalid
                if (!previews.delete(value.attemptId)) return ignored
                return { ok: true, frame: { type: 'attempt_reset', attemptId: value.attemptId,
                    revision: value.revision, reason: value.reason } }
            case 'text':
            case 'thinking': {
                if (typeof value.text !== 'string') return invalid
                const kind = value.type === 'text' ? 'text' : 'reasoning'
                if ([...previews.values()].some(channels => channels.has(kind))) return ignored
                return { ok: true, frame: { type: 'delta', kind, text: value.text,
                    attemptId: `committed-${step}`, revision: 0 } }
            }
            case 'final':
                if (dshSession === undefined || value.sessionId !== dshSession) return invalid
                return parseFrame(value.reason === null
                    ? JSON.stringify({ ...value, reason: { kind: 'completed' } })
                    : line)
            default:
                return parseFrame(line)
        }
    }
}
