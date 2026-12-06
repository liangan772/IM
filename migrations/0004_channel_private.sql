-- 私有频道。
--
-- 在此之前，挂在公会下的频道对**全体公会成员**可见：`@everyone` 角色打底，
-- 频道成员表只用来记 last_read_seq。这意味着公会里的「管理频道」「财务频道」
-- 无法存在——任何成员都能读。
--
-- 私有频道把语义反过来：`@everyone` 不打底，只有频道成员身份 + 显式覆盖
-- 生效。这和 Discord 的 private channel、Mattermost 的 private channel 是
-- 同一套模型，客户端不需要学新概念。
--
-- 用布尔列而不是新建一张 channel_visibility 表：可见性只有两态，且永远
-- 跟着频道行一起读，独立成表只会多一次 JOIN。

ALTER TABLE channels
    ADD COLUMN IF NOT EXISTS is_private boolean NOT NULL DEFAULT false;

-- 「某人能看到哪些频道」要用到 (guild_id, is_private) 的过滤，但真正的
-- 过滤条件是 channel_members 里的成员关系，所以不额外加索引：
-- 频道数量在一千以内，全表扫比维护一个低选择性的索引更快。
