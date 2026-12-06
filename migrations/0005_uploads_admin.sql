-- 上传确认 + 运营审计。
--
-- 这两张表解决的是同一类问题：**服务端之前只知道自己「签发过什么」，
-- 不知道「实际发生了什么」**。
--
-- * uploads：预签名只证明了「我允许你往这个 key 写」。对象到底有没有
--   写进去、写了多大、Content-Type 是什么，只有 HEAD 一次才知道。把
--   签发记录落库之后，确认接口才有东西可对照——否则任何人拿一个
--   拼出来的 key 都能让服务端替他背书。
-- * admin_audit_log：管理接口动的是别人的账号和内容。没有一张只增不改
--   的表记录「谁在什么时候对谁做了什么」，出了事只能靠翻应用日志，
--   而应用日志会轮转。

CREATE TABLE uploads (
    id          uuid PRIMARY KEY,
    owner_id    uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    object_key  text        NOT NULL UNIQUE,
    kind        text        NOT NULL,
    content_type text       NOT NULL,
    -- 签发时声明的大小上限。确认时用它判断，而不是用当前配置——
    -- 改了配置不该让在途的上传突然判失败。
    max_bytes   bigint      NOT NULL,
    size_bytes  bigint,
    etag        text,
    status      text        NOT NULL DEFAULT 'pending',
    created_at  timestamptz NOT NULL DEFAULT now(),
    confirmed_at timestamptz,
    CONSTRAINT uploads_status_chk CHECK (status IN ('pending','ready','rejected','expired'))
);

CREATE INDEX uploads_owner_idx ON uploads (owner_id, created_at DESC);
-- 只索引 pending：过期清理只扫这一小撮，ready 的行再多也不影响。
CREATE INDEX uploads_stale_idx ON uploads (created_at) WHERE status = 'pending';

CREATE TABLE admin_audit_log (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    actor_id    uuid        REFERENCES users(id) ON DELETE SET NULL,
    action      text        NOT NULL,
    target_type text        NOT NULL,
    target_id   text,
    detail      jsonb       NOT NULL DEFAULT '{}'::jsonb,
    ip          inet,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX admin_audit_created_idx ON admin_audit_log (created_at DESC);
CREATE INDEX admin_audit_target_idx ON admin_audit_log (target_type, target_id, created_at DESC);
