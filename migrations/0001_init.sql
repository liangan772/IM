-- 0001_init.sql
-- 全量初始 schema。约定：
--   * 主键统一 uuid（应用侧生成 uuid v7，时间有序）
--   * 时间一律 timestamptz，API 出口转毫秒整数
--   * 软删除统一 deleted_at，查询走部分索引
--   * 不使用 citext / ltree 扩展，跨环境可移植；大小写不敏感用 lower() 唯一索引

BEGIN;

-- ============ 身份 ============
CREATE TABLE users (
    id            uuid PRIMARY KEY,
    handle        text        NOT NULL,
    email         text        NOT NULL,
    password_hash text        NOT NULL,
    display_name  text        NOT NULL,
    avatar_key    text,
    status        text        NOT NULL DEFAULT 'active',
    guild_created_count int   NOT NULL DEFAULT 0,
    created_at    timestamptz NOT NULL DEFAULT now(),
    updated_at    timestamptz NOT NULL DEFAULT now(),
    deleted_at    timestamptz
);
CREATE UNIQUE INDEX users_handle_uq ON users (lower(handle)) WHERE deleted_at IS NULL;
CREATE UNIQUE INDEX users_email_uq  ON users (lower(email))  WHERE deleted_at IS NULL;

CREATE TABLE user_sessions (
    id           uuid PRIMARY KEY,
    user_id      uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    refresh_hash text        NOT NULL,
    ua           text,
    ip           inet,
    expires_at   timestamptz NOT NULL,
    revoked_at   timestamptz,
    created_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX user_sessions_user_idx ON user_sessions (user_id) WHERE revoked_at IS NULL;
CREATE UNIQUE INDEX user_sessions_hash_uq ON user_sessions (refresh_hash);

-- ============ IM ============
CREATE TABLE channels (
    id         uuid PRIMARY KEY,
    guild_id   uuid,
    kind       text        NOT NULL DEFAULT 'text',   -- text | announcement | dm | group
    name       text        NOT NULL,
    topic      text        NOT NULL DEFAULT '',
    last_seq   bigint      NOT NULL DEFAULT 0,
    created_by uuid        REFERENCES users(id) ON DELETE SET NULL,
    created_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz,
    CONSTRAINT channels_kind_chk CHECK (kind IN ('text','announcement','dm','group'))
);
CREATE INDEX channels_guild_idx ON channels (guild_id) WHERE deleted_at IS NULL;

CREATE TABLE channel_members (
    channel_id    uuid        NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    user_id       uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_read_seq bigint      NOT NULL DEFAULT 0,
    muted_until   timestamptz,
    joined_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (channel_id, user_id)
);
CREATE INDEX channel_members_user_idx ON channel_members (user_id);

CREATE TABLE messages (
    id            bigserial PRIMARY KEY,
    channel_id    uuid        NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    seq           bigint      NOT NULL,
    sender_id     uuid        REFERENCES users(id) ON DELETE SET NULL,
    kind          text        NOT NULL DEFAULT 'text',
    content       jsonb       NOT NULL,
    reply_to      bigint,
    client_msg_id uuid        NOT NULL,
    created_at    timestamptz NOT NULL DEFAULT now(),
    edited_at     timestamptz,
    deleted_at    timestamptz,
    CONSTRAINT messages_seq_uq UNIQUE (channel_id, seq),
    CONSTRAINT messages_client_uq UNIQUE (channel_id, client_msg_id)
);
CREATE INDEX messages_channel_seq_idx ON messages (channel_id, seq DESC) WHERE deleted_at IS NULL;
CREATE INDEX messages_sender_idx ON messages (sender_id, created_at DESC);

CREATE TABLE message_mentions (
    message_id bigint NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    user_id    uuid   NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    PRIMARY KEY (message_id, user_id)
);

-- ============ 事件与幂等 ============
CREATE TABLE outbox (
    id           bigserial PRIMARY KEY,
    aggregate    text        NOT NULL,
    aggregate_id uuid        NOT NULL,
    event_type   text        NOT NULL,
    payload      jsonb       NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    published_at timestamptz,
    attempts     int         NOT NULL DEFAULT 0
);
CREATE INDEX outbox_pending_idx ON outbox (id) WHERE published_at IS NULL;

CREATE TABLE processed_events (
    event_id     uuid        NOT NULL,
    consumer     text        NOT NULL,
    processed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (event_id, consumer)
);

-- ============ 公会 ============
CREATE TABLE guilds (
    id           uuid PRIMARY KEY,
    slug         text        NOT NULL,
    name         text        NOT NULL,
    owner_id     uuid        NOT NULL REFERENCES users(id) ON DELETE RESTRICT,
    icon_key     text,
    member_count int         NOT NULL DEFAULT 0,
    max_members  int         NOT NULL DEFAULT 500,
    level        text        NOT NULL DEFAULT 'C',
    created_at   timestamptz NOT NULL DEFAULT now(),
    deleted_at   timestamptz
);
CREATE UNIQUE INDEX guilds_slug_uq ON guilds (lower(slug)) WHERE deleted_at IS NULL;

CREATE TABLE guild_roles (
    id          uuid PRIMARY KEY,
    guild_id    uuid   NOT NULL REFERENCES guilds(id) ON DELETE CASCADE,
    name        text   NOT NULL,
    color       int    NOT NULL DEFAULT 0,
    permissions bigint NOT NULL DEFAULT 0,
    position    int    NOT NULL DEFAULT 0,
    is_default  bool   NOT NULL DEFAULT false
);
CREATE INDEX guild_roles_guild_idx ON guild_roles (guild_id);

CREATE TABLE guild_members (
    guild_id  uuid        NOT NULL REFERENCES guilds(id) ON DELETE CASCADE,
    user_id   uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    nick      text,
    role_ids  uuid[]      NOT NULL DEFAULT '{}',
    joined_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, user_id)
);
CREATE INDEX guild_members_role_idx ON guild_members USING gin (role_ids);

CREATE TABLE guild_invites (
    code      text PRIMARY KEY,
    guild_id  uuid        NOT NULL REFERENCES guilds(id) ON DELETE CASCADE,
    inviter_id uuid       NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    max_uses  int         NOT NULL DEFAULT 0,
    uses      int         NOT NULL DEFAULT 0,
    expires_at timestamptz,
    created_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE guild_bans (
    guild_id  uuid NOT NULL REFERENCES guilds(id) ON DELETE CASCADE,
    user_id   uuid NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    reason    text NOT NULL DEFAULT '',
    banned_by uuid REFERENCES users(id) ON DELETE SET NULL,
    until     timestamptz,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (guild_id, user_id)
);

CREATE TABLE guild_audit_logs (
    id          bigserial PRIMARY KEY,
    guild_id    uuid        NOT NULL REFERENCES guilds(id) ON DELETE CASCADE,
    actor_id    uuid        REFERENCES users(id) ON DELETE SET NULL,
    action      text        NOT NULL,
    target_type text,
    target_id   text,
    diff        jsonb,
    ip          inet,
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX guild_audit_guild_idx ON guild_audit_logs (guild_id, id DESC);

CREATE TABLE channel_overwrites (
    channel_id  uuid   NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    target_type text   NOT NULL,          -- role | member
    target_id   uuid   NOT NULL,
    allow       bigint NOT NULL DEFAULT 0,
    deny        bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (channel_id, target_type, target_id)
);

-- ============ 公约与证书 ============
CREATE TABLE agreements (
    id         text PRIMARY KEY,
    title      text        NOT NULL,
    short      text        NOT NULL DEFAULT '',
    version    text        NOT NULL,
    scope      text        NOT NULL DEFAULT '',
    summary    text        NOT NULL DEFAULT '',
    gate       text        NOT NULL DEFAULT '',
    clauses    jsonb       NOT NULL DEFAULT '[]'::jsonb,
    active     bool        NOT NULL DEFAULT true,
    builtin    bool        NOT NULL DEFAULT false,
    created_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE signatures (
    agreement_id text        NOT NULL REFERENCES agreements(id) ON DELETE CASCADE,
    user_id      uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    version      text        NOT NULL,
    signed_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (agreement_id, user_id)
);

CREATE TABLE cert_templates (
    id         uuid PRIMARY KEY,
    kind       text NOT NULL,
    name       text NOT NULL,
    version    int  NOT NULL DEFAULT 1,
    title_tpl  text NOT NULL,
    body_tpl   text NOT NULL DEFAULT '',
    layout     jsonb NOT NULL DEFAULT '{}'::jsonb,
    seal_key   text,
    active     bool NOT NULL DEFAULT true,
    UNIQUE (kind, version)
);

CREATE TABLE certificates (
    id             uuid PRIMARY KEY,
    code           text        NOT NULL UNIQUE,
    kind           text        NOT NULL,
    template_id    uuid        REFERENCES cert_templates(id) ON DELETE SET NULL,
    guild_id       uuid        REFERENCES guilds(id) ON DELETE CASCADE,
    holder_user_id uuid        REFERENCES users(id) ON DELETE CASCADE,
    status         text        NOT NULL DEFAULT 'issued',
    snapshot       jsonb       NOT NULL,
    issued_at      timestamptz NOT NULL DEFAULT now(),
    expires_at     timestamptz,
    revoked_at     timestamptz,
    revoke_reason  text,
    revoked_by     uuid        REFERENCES users(id) ON DELETE SET NULL,
    superseded_by  uuid        REFERENCES certificates(id) ON DELETE SET NULL,
    signature      text        NOT NULL DEFAULT '',
    key_id         text        NOT NULL DEFAULT '',
    payload_sha256 text        NOT NULL,
    CONSTRAINT certificates_status_chk CHECK (status IN ('issued','superseded','revoked','expired'))
);
CREATE INDEX certificates_guild_idx ON certificates (guild_id, kind);
CREATE INDEX certificates_holder_idx ON certificates (holder_user_id, kind);
CREATE UNIQUE INDEX certificates_office_uq ON certificates (guild_id, holder_user_id, kind)
    WHERE status = 'issued' AND kind <> 'charter';

CREATE TABLE certificate_events (
    id          bigserial PRIMARY KEY,
    cert_id     uuid        NOT NULL REFERENCES certificates(id) ON DELETE CASCADE,
    from_status text,
    to_status   text        NOT NULL,
    actor_id    uuid        REFERENCES users(id) ON DELETE SET NULL,
    reason      text        NOT NULL DEFAULT '',
    at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE cert_projection (
    guild_id       uuid NOT NULL,
    holder_user_id uuid NOT NULL,
    kind           text NOT NULL,
    active         bool NOT NULL DEFAULT true,
    valid_until    timestamptz,
    PRIMARY KEY (guild_id, holder_user_id, kind)
);

CREATE TABLE cert_verify_log (
    id     bigserial PRIMARY KEY,
    code   text NOT NULL,
    ip     inet,
    ua     text,
    result text NOT NULL,
    at     timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX cert_verify_code_idx ON cert_verify_log (code, at DESC);

-- ============ 社区 ============
CREATE TABLE communities (
    id          uuid PRIMARY KEY,
    slug        text        NOT NULL,
    name        text        NOT NULL,
    description text        NOT NULL DEFAULT '',
    owner_id    uuid        REFERENCES users(id) ON DELETE SET NULL,
    visibility  text        NOT NULL DEFAULT 'public',
    created_at  timestamptz NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX communities_slug_uq ON communities (lower(slug));

CREATE TABLE posts (
    id            uuid PRIMARY KEY,
    community_id  uuid        NOT NULL REFERENCES communities(id) ON DELETE CASCADE,
    author_id     uuid        REFERENCES users(id) ON DELETE SET NULL,
    title         text        NOT NULL,
    body_md       text        NOT NULL,
    body_html     text        NOT NULL DEFAULT '',
    status        text        NOT NULL DEFAULT 'published',
    like_count    int         NOT NULL DEFAULT 0,
    comment_count int         NOT NULL DEFAULT 0,
    hot_score     double precision NOT NULL DEFAULT 0,
    pinned        bool        NOT NULL DEFAULT false,
    created_at    timestamptz NOT NULL DEFAULT now(),
    deleted_at    timestamptz,
    CONSTRAINT posts_status_chk CHECK (status IN ('draft','pending','published','hidden','removed'))
);
CREATE INDEX posts_feed_idx ON posts (community_id, created_at DESC) WHERE status = 'published';
CREATE INDEX posts_hot_idx  ON posts (hot_score DESC) WHERE status = 'published';
CREATE INDEX posts_search_idx ON posts USING gin (to_tsvector('simple', title || ' ' || body_md));

CREATE TABLE comments (
    id         uuid PRIMARY KEY,
    post_id    uuid        NOT NULL REFERENCES posts(id) ON DELETE CASCADE,
    author_id  uuid        REFERENCES users(id) ON DELETE SET NULL,
    parent_id  uuid        REFERENCES comments(id) ON DELETE CASCADE,
    path       text        NOT NULL DEFAULT '',
    body_md    text        NOT NULL,
    like_count int         NOT NULL DEFAULT 0,
    created_at timestamptz NOT NULL DEFAULT now(),
    deleted_at timestamptz
);
CREATE INDEX comments_post_idx ON comments (post_id, created_at);

CREATE TABLE reactions (
    target_type text        NOT NULL,
    target_id   uuid        NOT NULL,
    user_id     uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    kind        text        NOT NULL DEFAULT 'like',
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (target_type, target_id, user_id, kind)
);

CREATE TABLE tags (
    id   uuid PRIMARY KEY,
    slug text NOT NULL UNIQUE,
    name text NOT NULL
);

CREATE TABLE post_tags (
    post_id uuid NOT NULL REFERENCES posts(id) ON DELETE CASCADE,
    tag_id  uuid NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (post_id, tag_id)
);

CREATE TABLE bookmarks (
    user_id    uuid        NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    post_id    uuid        NOT NULL REFERENCES posts(id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (user_id, post_id)
);

-- ============ 风控 ============
CREATE TABLE risk_facts (
    id          smallint PRIMARY KEY,
    name        text NOT NULL UNIQUE,
    ty          text NOT NULL,
    source      text NOT NULL,
    description text NOT NULL DEFAULT '',
    active      bool NOT NULL DEFAULT true
);

CREATE TABLE risk_rules (
    id         uuid        PRIMARY KEY,
    scope      text        NOT NULL,
    key        text        NOT NULL,
    priority   int         NOT NULL DEFAULT 100,
    version    int         NOT NULL DEFAULT 1,
    expr       jsonb       NOT NULL,
    score      int         NOT NULL DEFAULT 0,
    reason     text        NOT NULL,
    hard_deny  bool        NOT NULL DEFAULT false,
    stop       bool        NOT NULL DEFAULT false,
    canary_pct int         NOT NULL DEFAULT 0,
    enabled    bool        NOT NULL DEFAULT true,
    requires   text[]      NOT NULL DEFAULT '{}',
    note       text        NOT NULL DEFAULT '',
    updated_by uuid        REFERENCES users(id) ON DELETE SET NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (scope, key, version)
);

CREATE TABLE risk_rulesets (
    version      bigserial PRIMARY KEY,
    rule_keys    text[]      NOT NULL DEFAULT '{}',
    thresholds   jsonb       NOT NULL,
    diff         jsonb       NOT NULL DEFAULT '{}'::jsonb,
    published_by uuid        REFERENCES users(id) ON DELETE SET NULL,
    published_at timestamptz NOT NULL DEFAULT now(),
    note         text        NOT NULL DEFAULT ''
);

CREATE TABLE risk_decisions (
    id              bigserial PRIMARY KEY,
    trace_id        uuid        NOT NULL,
    subject_type    text        NOT NULL,
    subject_id      uuid,
    action          text        NOT NULL,
    facts           jsonb       NOT NULL,
    hits            jsonb       NOT NULL DEFAULT '[]'::jsonb,
    score           int         NOT NULL DEFAULT 0,
    decision        text        NOT NULL,
    ruleset_version bigint      NOT NULL DEFAULT 0,
    latency_us      int         NOT NULL DEFAULT 0,
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX risk_decisions_action_idx ON risk_decisions (action, created_at DESC);
CREATE INDEX risk_decisions_subject_idx ON risk_decisions (subject_id, created_at DESC);
CREATE INDEX risk_decisions_bad_idx ON risk_decisions (decision)
    WHERE decision IN ('Deny','Review');

COMMIT;
