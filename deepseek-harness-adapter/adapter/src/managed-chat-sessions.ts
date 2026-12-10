import { protocolFingerprint, type ExecutionPrincipal, type ProtocolStorage } from '@huaweicloud/agentarts-sdk/sdk/runtime'
import { RuntimeError, type SessionBinding, type SessionStore } from '@agentarts/harness-dsh-runtime'

const SCOPE = 'managed-chat-sessions'

export function managedChatSessionKey(principal: ExecutionPrincipal, sessionId: string) {
    return protocolFingerprint([SCOPE, principal.tenantId, principal.subject, sessionId])
}

export class ManagedChatSessions implements SessionStore {
    constructor(private readonly storage: ProtocolStorage) {}

    get(key: string) {
        return this.storage.get<SessionBinding>(SCOPE, key)
    }

    async bind(key: string, binding: SessionBinding): Promise<void> {
        await this.storage.update<SessionBinding>(SCOPE, key, previous => {
            if (previous && (previous.acpSessionId !== binding.acpSessionId || previous.cwd !== binding.cwd)) {
                throw new RuntimeError('Managed Chat session already has an ACP binding', {
                    code: 'session_conflict', statusCode: 409,
                })
            }
            return previous ?? binding
        })
    }
}
