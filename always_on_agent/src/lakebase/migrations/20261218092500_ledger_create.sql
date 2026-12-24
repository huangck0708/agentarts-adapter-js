-- 20261218092500_ledger_create.sql
-- Ledger：outbox.ledger（外部副作用 / 投递的幂等账本）。
-- 基线＝架构师 lakebase_inbox_outbox.sql（2026-12-23），严格按其 CREATE TABLE。
-- ledger 为 outbox 投递账本，归 outbox schema（用户 2026-12-23 确认），
-- 与 outbox.outbox_messages 同 schema，recovery 关联不跨 schema。
-- 每租户一库：租户即库边界，故无 tenant_id 列。
--
-- 实现说明（2026-12-23 重构）：
--   * Outbox 不去重（C2），幂等锚点落在本表：UNIQUE(agent_id, effect_type, stable_id)
--     保留（架构师 CREATE TABLE 内含此约束）；外部调用前条件写去重，租约围栏防并发重复调用。
--   * stable_id 为业务稳定 ID（如 send:{call_id} 或 outbox_id 字符串），与 effect_type 组成幂等键。
--   * outbox_id 改为 bigint（与 outbox.outbox_messages.outbox_id 的 BIGINT identity 一致）；
--     架构师原稿此列为 uuid，与其 outbox_messages.outbox_id bigint 自相矛盾，已反馈架构师，
--     本迁移按 bigint 落地以保证逻辑关联类型一致（无外键）。
--   * 「发送后结果未知」由 status='maybe_sent' 承载（outbox 无 unknown 状态）；
--     结果未知 -> maybe_sent，再核对为 sent / failed；outbox 回执核对引用本表。
--   * 无任何 CREATE INDEX（架构师 0 索引）；lease_expires_at 列保留以满足 sending_lease_ck。
-- 语句幂等（IF NOT EXISTS / COMMENT 可重放），经 Data API 按单语句拆分执行。

CREATE SCHEMA IF NOT EXISTS outbox;

CREATE TABLE IF NOT EXISTS outbox.ledger (
    ledger_id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    agent_id            text NOT NULL,
    effect_type         text NOT NULL,
    stable_id           text NOT NULL,
    status              text NOT NULL DEFAULT 'sending',
    outbox_id           bigint,
    provider_message_id text,
    attempts            integer NOT NULL DEFAULT 0,
    lease_owner         text,
    lease_token         uuid,
    lease_expires_at    timestamptz,
    last_error          text,
    sent_at             timestamptz,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),

    CONSTRAINT ledger_effect_key_uq UNIQUE (agent_id, effect_type, stable_id),
    CONSTRAINT ledger_effect_type_ck CHECK (btrim(effect_type) <> ''),
    CONSTRAINT ledger_stable_id_ck CHECK (char_length(stable_id) BETWEEN 1 AND 512),
    CONSTRAINT ledger_status_ck CHECK (
        status IN ('sending', 'sent', 'maybe_sent', 'failed')
    ),
    CONSTRAINT ledger_attempts_ck CHECK (attempts >= 0),
    CONSTRAINT ledger_sending_lease_ck CHECK (
        status <> 'sending'
        OR (lease_owner IS NOT NULL AND lease_token IS NOT NULL AND lease_expires_at IS NOT NULL)
    ),
    CONSTRAINT ledger_sent_time_ck CHECK (status <> 'sent' OR sent_at IS NOT NULL),
    CONSTRAINT ledger_failed_error_ck CHECK (status <> 'failed' OR last_error IS NOT NULL)
);

COMMENT ON TABLE outbox.ledger IS '外部副作用 / 投递的幂等账本；记录某次外部调用是否已发生';
COMMENT ON COLUMN outbox.ledger.ledger_id IS '账本记录 ID（UUID）';
COMMENT ON COLUMN outbox.ledger.agent_id IS 'Agent ID，隔离与逻辑分区键';
COMMENT ON COLUMN outbox.ledger.effect_type IS '外部副作用类型，如 outbox_delivery；与 stable_id 组成幂等键';
COMMENT ON COLUMN outbox.ledger.stable_id IS '稳定业务 ID，如 send:{call_id}；与 effect_type 组成幂等键';
COMMENT ON COLUMN outbox.ledger.status IS '副作用状态：sending（在途）/ sent（成功）/ maybe_sent（结果未知）/ failed（确定未发生）';
COMMENT ON COLUMN outbox.ledger.outbox_id IS '对应 Outbox ID（bigint），逻辑关联 outbox.outbox_messages.outbox_id；无外键';
COMMENT ON COLUMN outbox.ledger.provider_message_id IS '外部系统返回的消息 ID 或操作结果 ID';
COMMENT ON COLUMN outbox.ledger.attempts IS '已尝试发送次数';
COMMENT ON COLUMN outbox.ledger.lease_owner IS '当前领取者（dispatcher/执行者）标识';
COMMENT ON COLUMN outbox.ledger.lease_token IS '本次发送的围栏令牌，防并发重复调用';
COMMENT ON COLUMN outbox.ledger.lease_expires_at IS '发送租约到期时间（保留列，满足 sending CHECK）；过期意味着结果可能未知';
COMMENT ON COLUMN outbox.ledger.last_error IS '最近一次明确失败的原因';
COMMENT ON COLUMN outbox.ledger.sent_at IS '外部调用成功时间；status=sent 时必填';
COMMENT ON COLUMN outbox.ledger.created_at IS '记录创建时间';
COMMENT ON COLUMN outbox.ledger.updated_at IS '最后更新时间；由应用显式维护';