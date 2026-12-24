-- 20261218092000_outbox_create_messages.sql
-- Outbox：outbox.outbox_messages（每 Agent 串行投递）。
-- 基线＝架构师 lakebase_inbox_outbox.sql（2026-12-23），严格按其 CREATE TABLE。
-- 每租户一库：租户即库边界，故无 tenant_id 列；查询一律按 agent_id 等值过滤。
--
-- 实现说明（2026-12-23 重构）：
--   * outbox_id 为 BIGINT GENERATED ALWAYS AS IDENTITY 主键，取代原 seq＋序列；
--     每 Agent 内按 outbox_id（identity 单调）保序投递，无需应用层分配序号。
--   * 无 stable_id 列、无 UNIQUE(agent_id, stable_id)：Outbox 不去重（C2，至少一次），
--     每次 enqueue 建新消息；幂等锚点移交 outbox.ledger（按 effect_type＋stable_id）。
--   * Message.message_id（冻结消费方字段）不再映射专列，改存入 correlation JSON。
--   * event_id 为 bigint，逻辑关联 inbox.inbox_events.event_id（无外键）。
--   * 无任何 CREATE INDEX（架构师 0 索引）；每 Agent 单活靠单语句条件 UPDATE
--     （WHERE NOT EXISTS dispatching）保证，领取原子性契约移交 Dispatcher（B11）。
--   * lease_expires_at 列保留以满足 dispatching_lease_ck（dispatching 时三列非空），
--     但本期不做过期回收/续租（B9/C1）；结算仅按 lease_token 匹配围栏。
--   * target_ref 列保留（架构师 DDL），由通道目标直接提供或置 NULL；
--     不再由 ordering_key 派生写入（ordering_key 已删除，O2）。
-- 语句幂等（IF NOT EXISTS / COMMENT 可重放），经 Data API 按单语句拆分执行。

CREATE SCHEMA IF NOT EXISTS outbox;

CREATE TABLE IF NOT EXISTS outbox.outbox_messages (
    outbox_id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    agent_id            text NOT NULL,
    event_id            bigint,
    session_id          text,
    target_channel      text NOT NULL,
    target_ref          text,
    correlation         jsonb NOT NULL DEFAULT '{}'::jsonb,
    payload             jsonb NOT NULL DEFAULT '{}'::jsonb,
    status              text NOT NULL DEFAULT 'pending',
    attempts            integer NOT NULL DEFAULT 0,
    max_attempts        integer NOT NULL DEFAULT 4,
    next_attempt_at     timestamptz NOT NULL DEFAULT now(),
    lease_owner         text,
    lease_token         uuid,
    lease_expires_at    timestamptz,
    provider_message_id text,
    last_error          text,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    dispatched_at       timestamptz,

    CONSTRAINT outbox_messages_target_channel_ck CHECK (
        target_channel IN ('im_message', 'im_card', 'web_inject', 'web_inbox', 'push')
    ),
    CONSTRAINT outbox_messages_status_ck CHECK (
        status IN ('pending', 'dispatching', 'done', 'dead')
    ),
    CONSTRAINT outbox_messages_target_ref_ck CHECK (
        target_ref IS NULL OR btrim(target_ref) <> ''
    ),
    CONSTRAINT outbox_messages_correlation_ck CHECK (jsonb_typeof(correlation) = 'object'),
    CONSTRAINT outbox_messages_attempts_ck CHECK (
        attempts >= 0 AND max_attempts >= 1 AND attempts <= max_attempts
    ),
    CONSTRAINT outbox_messages_dispatching_lease_ck CHECK (
        status <> 'dispatching'
        OR (lease_owner IS NOT NULL AND lease_token IS NOT NULL AND lease_expires_at IS NOT NULL)
    ),
    CONSTRAINT outbox_messages_done_time_ck CHECK (
        status <> 'done' OR dispatched_at IS NOT NULL
    ),
    CONSTRAINT outbox_messages_dead_error_ck CHECK (
        status <> 'dead' OR last_error IS NOT NULL
    )
);

COMMENT ON TABLE outbox.outbox_messages IS '出站消息与投递任务队列；每 Agent 按 outbox_id（identity 单调）串行投递，同会话有序自然成立';
COMMENT ON COLUMN outbox.outbox_messages.outbox_id IS '平台出向消息 ID（BIGINT identity 主键）；入队顺序事实，每 Agent 内单调保序';
COMMENT ON COLUMN outbox.outbox_messages.agent_id IS 'Agent ID，隔离与逻辑分区键';
COMMENT ON COLUMN outbox.outbox_messages.event_id IS '来源事件 ID（bigint），逻辑关联 inbox.inbox_events.event_id；不设外键';
COMMENT ON COLUMN outbox.outbox_messages.session_id IS '所属会话 ID，逻辑关联会话；不设外键';
COMMENT ON COLUMN outbox.outbox_messages.target_channel IS '投递通道：im_message/im_card/web_inject/web_inbox/push';
COMMENT ON COLUMN outbox.outbox_messages.target_ref IS '通道目标引用（thread_id/session_id/user_id 或下游标识）；由通道目标直接提供或置 NULL';
COMMENT ON COLUMN outbox.outbox_messages.correlation IS '回链元数据 JSON（agent/session/call/message_id 等）＋投递元数据，供审批卡与会话回调查找';
COMMENT ON COLUMN outbox.outbox_messages.payload IS '出向消息内容 JSON';
COMMENT ON COLUMN outbox.outbox_messages.status IS '投递状态：pending/dispatching/done/dead';
COMMENT ON COLUMN outbox.outbox_messages.attempts IS '已投递尝试次数';
COMMENT ON COLUMN outbox.outbox_messages.max_attempts IS '最大投递尝试次数；耗尽后转 dead';
COMMENT ON COLUMN outbox.outbox_messages.next_attempt_at IS '下次允许投递的时间（退避重试）';
COMMENT ON COLUMN outbox.outbox_messages.lease_owner IS '当前领取者（dispatcher）标识';
COMMENT ON COLUMN outbox.outbox_messages.lease_token IS '本次投递的 fencing token';
COMMENT ON COLUMN outbox.outbox_messages.lease_expires_at IS '投递租约到期时间（保留列，满足 dispatching CHECK）；本期不做过期回收/续租';
COMMENT ON COLUMN outbox.outbox_messages.provider_message_id IS '外部通道返回的消息 ID 或回调 ID（原 remote_id）';
COMMENT ON COLUMN outbox.outbox_messages.last_error IS '最近一次投递失败原因';
COMMENT ON COLUMN outbox.outbox_messages.created_at IS '消息创建时间';
COMMENT ON COLUMN outbox.outbox_messages.updated_at IS '最后更新时间；由应用显式维护';
COMMENT ON COLUMN outbox.outbox_messages.dispatched_at IS '投递成功时间；status=done 时必填';