-- 20261218091000_inbox_create_events.sql
-- Inbox：inbox.inbox_events（事件唯一事实源）。
-- 每租户一库：租户即库边界，故无 tenant_id 列；查询一律按 agent_id 等值过滤。
--
-- 命名约定：
--   * id 为 BIGINT GENERATED ALWAYS AS IDENTITY 主键，是数据库行号，仅在本库内有效；
--   * event_id 为来源侧事件 ID（text，如 im-11 / callback-93），用于展示、回链与排查；
--   * dedup_key 为 (source_type, id_scope, event_id) 的编码，唯一约束 (agent_id, dedup_key)
--     由数据库保证幂等，不再依赖应用层 SELECT-then-INSERT 的尽力而为。
--   * 入队顺序事实即 identity 单调递增，无需应用层分配序号。
--
-- 其它说明：
--   * 无额外 CREATE INDEX（后续按 Data API 查询形态再补）；单活靠「存在 processing 行」判定。
--   * lease_owner/lease_token 保留作归属围栏；lease_expires_at 列保留但本期
--     不做过期回收/续租（B9/C1），complete/fail 仅按 lease_token 匹配围栏。
--   * extra_metadata 只承载 content_hash 与 id_scope，不再存来源事件 ID。
-- 语句幂等（IF NOT EXISTS / COMMENT 可重放），经 Data API 按单语句拆分执行。

CREATE SCHEMA IF NOT EXISTS inbox;

CREATE TABLE IF NOT EXISTS inbox.inbox_events (
    id               bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    agent_id         text NOT NULL,
    event_id         text NOT NULL,
    event_type       text NOT NULL,
    session_id       text,
    source_type      text NOT NULL,
    source_metadata  jsonb NOT NULL DEFAULT '{}'::jsonb,
    dedup_key        text NOT NULL,
    payload          jsonb NOT NULL DEFAULT '{}'::jsonb,
    status           text NOT NULL DEFAULT 'pending',
    priority         integer NOT NULL DEFAULT 10,
    attempts         integer NOT NULL DEFAULT 0,
    max_attempts     integer NOT NULL DEFAULT 5,
    available_at     timestamptz NOT NULL DEFAULT now(),
    lease_owner      text,
    lease_token      uuid,
    lease_expires_at timestamptz,
    last_error       text,
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    processed_at     timestamptz,
    extra_metadata   jsonb NOT NULL DEFAULT '{}'::jsonb,

    CONSTRAINT inbox_events_event_type_ck CHECK (
        event_type IN (
            'user_message', 'mention', 'trigger',
            'schedule_fire', 'followup_fire', 'approval_reply'
        )
    ),
    CONSTRAINT inbox_events_source_type_ck CHECK (
        source_type IN ('im', 'web', 'trigger', 'timer', 'followup', 'callback')
    ),
    CONSTRAINT inbox_events_status_ck CHECK (
        status IN ('pending', 'processing', 'done', 'failed')
    ),
    CONSTRAINT inbox_events_priority_ck CHECK (priority BETWEEN 0 AND 100),
    CONSTRAINT inbox_events_attempts_ck CHECK (
        attempts >= 0 AND max_attempts >= 1 AND attempts <= max_attempts
    ),
    CONSTRAINT inbox_events_event_id_ck CHECK (
        char_length(event_id) BETWEEN 1 AND 512
    ),
    CONSTRAINT inbox_events_dedup_key_ck CHECK (
        char_length(dedup_key) BETWEEN 1 AND 512
    ),
    CONSTRAINT inbox_dedup_uq UNIQUE (agent_id, dedup_key)
);

COMMENT ON TABLE inbox.inbox_events IS '事件收件箱与唯一事实源；去重、排序、租约和重试均在此表';
COMMENT ON COLUMN inbox.inbox_events.id IS 'Inbox 行号（BIGINT identity 主键）；仅本库有效，用于去重、排序与关联';
COMMENT ON COLUMN inbox.inbox_events.agent_id IS 'Agent ID，隔离与逻辑分区键；查询必须按此过滤';
COMMENT ON COLUMN inbox.inbox_events.event_id IS '来源侧事件 ID（原始值，text，如 im-11/callback-93）；用于展示、回链与排查';
COMMENT ON COLUMN inbox.inbox_events.event_type IS '事件类型：user_message/mention/trigger/schedule_fire/followup_fire/approval_reply';
COMMENT ON COLUMN inbox.inbox_events.session_id IS '续会话事件的会话 ID；任务类事件必须为空，由 Worker 新建会话';
COMMENT ON COLUMN inbox.inbox_events.source_type IS '来源类型：im/web/trigger/timer/followup/callback';
COMMENT ON COLUMN inbox.inbox_events.source_metadata IS '来源元数据 JSON 对象；IM 来源可携带 channel_id/thread_id 等回复信息';
COMMENT ON COLUMN inbox.inbox_events.dedup_key IS '来源幂等键编码 (source_type,id_scope,event_id)；唯一约束 (agent_id,dedup_key) 由数据库保证';
COMMENT ON COLUMN inbox.inbox_events.payload IS '事件内容 JSON（用户消息/@/触发器/定时到期/审批答复）';
COMMENT ON COLUMN inbox.inbox_events.status IS '事件状态：pending/processing/done/failed';
COMMENT ON COLUMN inbox.inbox_events.priority IS '优先级，数值越小越优先；定时类 0，trigger 5，审批 8，用户消息 10';
COMMENT ON COLUMN inbox.inbox_events.attempts IS '已领取次数；达到 max_attempts 后不再重试';
COMMENT ON COLUMN inbox.inbox_events.max_attempts IS '最大领取/重试次数';
COMMENT ON COLUMN inbox.inbox_events.available_at IS '最早可领取时间；失败重试退避写在这里';
COMMENT ON COLUMN inbox.inbox_events.lease_owner IS '当前领取者（Worker）标识';
COMMENT ON COLUMN inbox.inbox_events.lease_token IS '本次领取的 fencing token，用于阻止非归属 Worker 写回';
COMMENT ON COLUMN inbox.inbox_events.lease_expires_at IS '租约到期时间（保留列）；本期不做过期回收/续租，单活靠 processing 存在性判定';
COMMENT ON COLUMN inbox.inbox_events.last_error IS '最近一次处理失败原因';
COMMENT ON COLUMN inbox.inbox_events.created_at IS '事件创建时间';
COMMENT ON COLUMN inbox.inbox_events.updated_at IS '最后更新时间；由应用显式维护';
COMMENT ON COLUMN inbox.inbox_events.processed_at IS '进入 done/failed 终态的时间';
COMMENT ON COLUMN inbox.inbox_events.extra_metadata IS '扩展元数据 JSON 对象；只承载 content_hash 与 id_scope';