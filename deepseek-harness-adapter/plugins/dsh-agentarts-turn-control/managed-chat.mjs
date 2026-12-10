import { randomUUID } from 'node:crypto'

function update(sessionId, details) {
    process.stdout.write(JSON.stringify({ jsonrpc: '2.0', method: 'session/update',
        params: { sessionId, update: details } }) + '\n')
}

/** Publish DSH facts over the managed run's existing ACP connection. */
export function mountManagedChatHooks(ctx, turns) {
    ctx.on('agent/assistant-stream', ({ agent, frame }) => {
        const state = turns.get(agent.session.id)
        if (!state) return
        if (frame.type === 'start') state.attempt = { started: performance.now() }
        if (frame.type === 'chunk' && state.attempt && state.attempt.first === undefined &&
            /^(text|reasoning|tool-call)-/.test(frame.chunk.type)) {
            state.attempt.first = performance.now()
        }
    }, { global: true })

    ctx.on('session/event', (session, event) => {
        const state = turns.get(session.id)
        if (!state || event.type !== 'assistant/message' || !event.data.usage) return
        const { message, usage, interrupted } = event.data
        const timing = state.attempt
        const finished = performance.now()
        const asked = message.content.some(block => block.type === 'tool-call' &&
            ['ask_user_question', 'exit_plan_mode'].includes(block.name))
        update(session.id, { sessionUpdate: 'agentarts_model_usage', usage, model: message.source.model,
            resultType: interrupted || asked ? 'interrupt' : 'answer',
            ...(timing?.first === undefined ? {} : {
                latency: finished - timing.started,
                firstToken: timing.first - timing.started,
            }),
        })
    }, { global: true })

    ctx.on('user-questions/request', async ({ agent, questions, signal }, next) => {
        const state = agent && turns.get(agent.session.id)
        if (!state || state.stopping || state.question) return next()
        if (questions.length > 4 || questions.some(item => !item.question.trim() ||
            item.options?.length > 4 || item.options?.some(option => !option.label || option.label.length > 256))) {
            throw new Error('Ask at most four questions with at most four options each')
        }
        const id = randomUUID()
        const reply = Promise.withResolvers()
        const source = questions.some(item => item.intent?.kind === 'plan-review' || item.intent?.kind === 'approval')
            ? 'confirm_interrupt' : 'ask_user_interrupt'
        const onAbort = () => reply.resolve({ answers: [] })
        signal?.throwIfAborted()
        signal?.addEventListener('abort', onAbort, { once: true })
        state.question = { id, reply, questions }
        try {
            update(agent.session.id, { sessionUpdate: 'agentarts_question', id, source,
                questions: questions.map(item => ({
                    question: [item.question, item.detail].filter(Boolean).join('\n\n').slice(0, 4096),
                    ...(item.header === undefined ? {} : { header: item.header.slice(0, 256) }),
                    ...(item.multiSelect === undefined ? {} : { multi_select: item.multiSelect }),
                    ...(item.options === undefined ? {} : { options: item.options.map(option => ({
                        label: option.label,
                        ...(option.description === undefined ? {} : { description: option.description.slice(0, 4096) }),
                    })) }),
                })),
            })
            return await reply.promise
        } finally {
            signal?.removeEventListener('abort', onAbort)
            if (state.question?.id === id) state.question = undefined
        }
    }, { global: true })
}

export function acceptAnswer(state, payload) {
    const pending = state.question
    if (!pending || pending.id !== payload?.id || !Array.isArray(payload.answers) ||
        (payload.answers.length && payload.answers.length !== pending.questions.length)) return false
    state.question = undefined
    pending.reply.resolve({ answers: payload.answers.map((answer, index) => ({
        id: pending.questions[index].id,
        selected: answer.selected_options,
        ...(answer.custom_input === undefined ? {} : { custom: answer.custom_input }),
    })) })
    return true
}
