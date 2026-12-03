import { describe, expect, it } from 'vitest'
import { headlessFrames } from '../src/headless-frames.js'

describe('Headless stdout', () => {
    it('forwards previews and retries, and projects the authoritative final frame', () => {
        const decode = headlessFrames('external-session')
        const frame = (body: object) => decode(JSON.stringify(body))
        const sessionId = 'session-dsh'
        expect(frame({ type: 'session', sessionId, cwd: '/workspace' })).toMatchObject({ frame: { sessionId: 'external-session' } })
        expect(frame({ type: 'status', phase: 'step_start' })).toMatchObject({ ok: true })
        expect(frame({ type: 'text_delta', sessionId: 'other-agent', attemptId: 'other', revision: 1, text: 'Hidden' })).toMatchObject({ reason: 'empty' })
        expect(frame({ type: 'text_delta', sessionId, attemptId: 'retry', revision: 1, text: 'Discard me' })).toMatchObject({ frame: { type: 'delta', kind: 'text', attemptId: 'retry' } })
        expect(frame({ type: 'attempt_reset', sessionId, attemptId: 'retry', revision: 2, reason: 'retry' })).toMatchObject({ frame: { type: 'attempt_reset', attemptId: 'retry' } })
        expect(frame({ type: 'text_delta', sessionId, attemptId: 'good', revision: 1, text: 'Answer' })).toMatchObject({ frame: { type: 'delta', text: 'Answer' } })
        expect(frame({ type: 'text', text: 'Answer' })).toMatchObject({ reason: 'empty' })
        expect(frame({ type: 'thinking', text: 'Committed reasoning' })).toMatchObject({ frame: { type: 'delta', kind: 'reasoning' } })
        expect(frame({ type: 'final', sessionId, text: 'Answer', reason: null })).toMatchObject({ frame: { type: 'final', sessionId, text: 'Answer', reason: { kind: 'completed' } } })
        expect(frame({ type: 'final', sessionId: 'wrong', text: 'Answer', reason: null })).toMatchObject({ reason: 'invalid' })
    })
})
