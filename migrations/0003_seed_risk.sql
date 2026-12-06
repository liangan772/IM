-- 0003_seed_risk.sql
-- 初始规则集。
--
-- 这些规则不是「示例」，是**上线即生效的默认策略**，所以每一条都写了
-- 为什么是这个分数。运营可以在后台改，但改之前至少有一份能跑的东西，
-- 而不是让引擎空转（空规则集 = 所有请求 Allow，且很难被发现）。
--
-- 分数口径参考 docs/risk-engine.md §5：
--   20 以下  基本无害（Observe 档都没到）
--   20–44    需要观察
--   45–69    需要挑战（验证码/二次确认）
--   70–89    进人工复核
--   90 以上  直接拒绝

BEGIN;

-- 阈值。规则集版本 1 的起点。
INSERT INTO risk_rulesets (version, rule_keys, thresholds, note)
VALUES (
    1,
    ARRAY[
        'msg.flood.10s',
        'msg.flood.1m',
        'msg.link_farm.newbie',
        'post.flood.1m',
        'cert.duplicate_owner'
    ],
    '{"observe":20,"challenge":45,"review":70,"deny":90}'::jsonb,
    '初始规则集'
);
SELECT setval('risk_rulesets_version_seq', 1, true);

-- 1) 10 秒内超过 10 条：手速异常，但可能是正常活跃用户。
--    45 分落在 Challenge 档，前端弹一次确认即可，不打断正常聊天。
INSERT INTO risk_rules (id, scope, key, priority, version, expr, score, reason,
                        hard_deny, stop, canary_pct, enabled, requires, note)
VALUES (
    gen_random_uuid(), 'message.create', 'msg.flood.10s', 10, 1,
    '{"fact":"rate.msg_10s","op":"gte","value":10}'::jsonb,
    45, 'FLOOD_10S', false, false, 0, true,
    ARRAY['rate.msg_10s'],
    '需要 Redis 速率；Redis 不可用时本条整跳，不会误判'
);

-- 2) 1 分钟超过 30 条：确定是刷屏。90 分直接拒绝。
INSERT INTO risk_rules (id, scope, key, priority, version, expr, score, reason,
                        hard_deny, stop, canary_pct, enabled, requires, note)
VALUES (
    gen_random_uuid(), 'message.create', 'msg.flood.1m', 11, 1,
    '{"fact":"rate.msg_1m","op":"gte","value":30}'::jsonb,
    50, 'FLOOD_1M', false, false, 0, true,
    ARRAY['rate.msg_1m'],
    '与 10s 规则叠加后可突破 90 分'
);

-- 3) 新号 + 大量外链：最典型的引流号形态。
--    all 里两个条件缺一不可，所以 requires 只写实际用到的字段。
INSERT INTO risk_rules (id, scope, key, priority, version, expr, score, reason,
                        hard_deny, stop, canary_pct, enabled, requires, note)
VALUES (
    gen_random_uuid(), 'message.create', 'msg.link_farm.newbie', 5, 1,
    '{"all":[{"fact":"content.link_count","op":"gte","value":5},
              {"fact":"user.account_age_hours","op":"lt","value":24}]}'::jsonb,
    70, 'LINK_FARM_NEWBIE', false, false, 0, true,
    ARRAY['content.link_count','user.account_age_hours'],
    '账号年龄取不到时整条跳过，不会把「未知」当成「很新」'
);

-- 4) 发帖频率。帖子比消息重，阈值低得多。
INSERT INTO risk_rules (id, scope, key, priority, version, expr, score, reason,
                        hard_deny, stop, canary_pct, enabled, requires, note)
VALUES (
    gen_random_uuid(), 'post.create', 'post.flood.1m', 10, 1,
    '{"fact":"rate.post_1m","op":"gte","value":5}'::jsonb,
    60, 'POST_FLOOD', false, false, 0, true,
    ARRAY['rate.post_1m'],
    '一分钟 5 帖，正常用户达不到'
);

-- 5) 影子规则：canary_pct = -1。
--    只记录命中，不影响裁决。上线任何新规则都应先跑影子，用真实流量
--    验证误杀率，再决定是否转为全量。
INSERT INTO risk_rules (id, scope, key, priority, version, expr, score, reason,
                        hard_deny, stop, canary_pct, enabled, requires, note)
VALUES (
    gen_random_uuid(), 'cert.apply', 'cert.duplicate_owner', 50, 1,
    '{"fact":"cert.duplicate_owner","op":"eq","value":true}'::jsonb,
    40, 'CERT_DUPLICATE_OWNER', false, false, -1, true,
    ARRAY['cert.duplicate_owner'],
    '影子模式：先观察一周再决定是否计分'
);

COMMIT;
