export interface ProtocolEvent {
    type: string
    [field: string]: unknown
}

export type ExecuteProtocolTurn = (
    principal: { tenantId: string; subject: string },
    id: string,
    prompt: string,
    signal: AbortSignal,
    publish: (event: ProtocolEvent) => void | Promise<void>,
) => Promise<{ output: string; stopReason: string }>

export interface ProtocolContext<Host> {
    get(name: 'agentArtsHost'): Host
    effect(setup: () => () => Promise<void>, name: string): void
}
