import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    environment: 'node',
    include: [
      '{helper,precheck}/test/**/*.test.ts',
      'plugins/dsh-agentarts-{assistant-stream,task-optimizer,session-checkpoint-policy,session-persistence-jsonl}/test/**/*.test.ts',
    ],
    testTimeout: 30_000,
  },
});
