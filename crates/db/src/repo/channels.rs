//! 频道与成员关系。
//!
//! `channels.last_seq` 是频道内消息的**唯一序号源**。所有写消息的路径都必须
//! 通过 `bump_seq`（在事务内 `UPDATE ... RETURNING`）拿号，不允许应用侧自己
//! 算。单行原子自增保证单调；允许空洞（事务回滚会留下空号），客户端必须
//! 按 seq 排序，不能假设连续。

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{ChannelMemberRow, ChannelRow, GuildRoleRow, OverwriteRow, PermInputs};

pub struct NewChannel<'a> {
    pub id: Uuid,
    pub guild_id: Option<Uuid>,
    pub kind: &'a str,
    pub name: &'a str,
    pub topic: &'a str,
    pub created_by: Uuid,
    pub is_private: bool,
}

pub async fn create(conn: &mut PgConnection, c: NewChannel<'_>) -> Result<ChannelRow> {
    sqlx::query_as::<_, ChannelRow>(
        r#"
        INSERT INTO channels (id, guild_id, kind, name, topic, created_by, is_private)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        RETURNING id, guild_id, kind, name, topic, last_seq, created_by, created_at, is_private
        "#,
    )
    .bind(c.id)
    .bind(c.guild_id)
    .bind(c.kind)
    .bind(c.name)
    .bind(c.topic)
    .bind(c.created_by)
    .bind(c.is_private)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)
}

pub async fn by_id(pool: &PgPool, id: Uuid) -> Result<Option<ChannelRow>> {
    sqlx::query_as::<_, ChannelRow>(
        r#"
        SELECT id, guild_id, kind, name, topic, last_seq, created_by, created_at, is_private
        FROM channels
        WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn get(pool: &PgPool, id: Uuid) -> Result<ChannelRow> {
    by_id(pool, id).await?.ok_or(Error::NotFound)
}

/// 改频道元信息。只更新传了值的字段（`COALESCE`）。
///
/// 可见性也能改，但**从公开切到私有不会自动把现有公会成员加进成员表**：
/// 那等于「悄悄地让所有人继续看得见」，与操作者点下这个开关的意图相反。
/// 切换后实际只有频道成员可见，这一点在接口文档里要明说。
pub async fn update_channel(
    pool: &PgPool,
    id: Uuid,
    name: Option<&str>,
    topic: Option<&str>,
    is_private: Option<bool>,
) -> Result<ChannelRow> {
    sqlx::query_as::<_, ChannelRow>(
        r#"
        UPDATE channels
        SET name       = COALESCE($2, name),
            topic      = COALESCE($3, topic),
            is_private = COALESCE($4, is_private)
        WHERE id = $1 AND deleted_at IS NULL
        RETURNING id, guild_id, kind, name, topic, last_seq, created_by, created_at, is_private
        "#,
    )
    .bind(id)
    .bind(name)
    .bind(topic)
    .bind(is_private)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)?
    .ok_or(Error::NotFound)
}

/// 软删频道。不删消息：消息行还挂在频道上，只有频道行被标记。
///
/// 物理删除会连带 CASCADE 掉 `messages`（`ON DELETE CASCADE`），一次误操作
/// 就是一个频道的全部历史直接消失。软删保留了一切，恢复只需清空这一列。
pub async fn soft_delete(pool: &PgPool, id: Uuid) -> Result<()> {
    let r =
        sqlx::query("UPDATE channels SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
            .bind(id)
            .execute(pool)
            .await
            .map_err(Error::Db)?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

pub async fn add_member(conn: &mut PgConnection, channel_id: Uuid, user_id: Uuid) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO channel_members (channel_id, user_id)
        VALUES ($1, $2)
        ON CONFLICT (channel_id, user_id) DO NOTHING
        "#,
    )
    .bind(channel_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 批量加人。返回**实际新增**的人数。
///
/// 用一条 `INSERT ... SELECT unnest(...)` 而不是循环：批量加 50 个人时，
/// 50 次往返的代价远大于一次；而且单条语句天然原子，不会出现「加到一半
/// 报错，前 20 个人已经在群里」的中间态。
///
/// `ON CONFLICT DO NOTHING` 让重复邀请幂等，`rows_affected` 因此只统计
/// 真正新增的人——调用方想告诉前端「实际加了几个」时不用再查一次。
pub async fn add_members(
    conn: &mut PgConnection,
    channel_id: Uuid,
    user_ids: &[Uuid],
) -> Result<u64> {
    if user_ids.is_empty() {
        return Ok(0);
    }
    let r = sqlx::query(
        r#"
        INSERT INTO channel_members (channel_id, user_id)
        SELECT $1, unnest($2::uuid[])
        ON CONFLICT (channel_id, user_id) DO NOTHING
        "#,
    )
    .bind(channel_id)
    .bind(user_ids)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.rows_affected())
}

/// 移除成员。走事务版：踢人要和审计、控制面事件写在同一个事务里。
///
/// 事件类型是 `channel.member.removed`，由 worker 投递到 `im:control`。
/// 网关收到后会把该用户在**所有节点**上的相关连接从该频道退订——
/// 否则被踢的人在重连之前仍会继续收到频道广播（WS 订阅不查库）。
/// 这是「踢人不生效」这类安全问题的唯一正确堵法：靠一次推送去撤销状态，
/// 而不是靠每条广播都去查一次权限。
pub async fn remove_member(conn: &mut PgConnection, channel_id: Uuid, user_id: Uuid) -> Result<()> {
    let r = sqlx::query("DELETE FROM channel_members WHERE channel_id = $1 AND user_id = $2")
        .bind(channel_id)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;

    // 不在频道成员表里（比如公会频道从未显式加成员）：不算错误，
    // 但也就没必要广播。事件只在「真的被移除」时发。
    if r.rows_affected() == 0 {
        return Ok(());
    }

    let payload = serde_json::json!({
        "type": "channel.member.removed",
        "channel_id": channel_id,
        "user_id": user_id,
    });
    super::outbox::enqueue(
        conn,
        "channel",
        channel_id,
        "channel.member.removed",
        &payload,
    )
    .await?;
    Ok(())
}

pub async fn is_member(pool: &PgPool, channel_id: Uuid, user_id: Uuid) -> Result<bool> {
    let r: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM channel_members WHERE channel_id = $1 AND user_id = $2")
            .bind(channel_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;
    Ok(r.is_some())
}

pub async fn members_of(pool: &PgPool, channel_id: Uuid) -> Result<Vec<ChannelMemberRow>> {
    sqlx::query_as::<_, ChannelMemberRow>(
        r#"
        SELECT channel_id, user_id, last_read_seq, muted_until, joined_at
        FROM channel_members
        WHERE channel_id = $1
        ORDER BY joined_at
        "#,
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 某用户可见的频道列表（他加入的）。
pub async fn list_for_user(pool: &PgPool, user_id: Uuid) -> Result<Vec<ChannelRow>> {
    sqlx::query_as::<_, ChannelRow>(
        r#"
        SELECT c.id, c.guild_id, c.kind, c.name, c.topic, c.last_seq, c.created_by,
               c.created_at, c.is_private
        FROM channels c
        JOIN channel_members m ON m.channel_id = c.id
        WHERE m.user_id = $1 AND c.deleted_at IS NULL
        ORDER BY c.created_at DESC
        LIMIT 200
        "#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 公会下所有公开频道。私有频道不在这里出现——它们只能通过邀请进入。
pub async fn list_public_for_guild(pool: &PgPool, guild_id: Uuid) -> Result<Vec<ChannelRow>> {
    sqlx::query_as::<_, ChannelRow>(
        r#"
        SELECT id, guild_id, kind, name, topic, last_seq, created_by, created_at, is_private
        FROM channels
        WHERE guild_id = $1 AND deleted_at IS NULL AND is_private = false
        ORDER BY created_at DESC
        LIMIT 200
        "#,
    )
    .bind(guild_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 事务内取号。返回新的 `last_seq`。
///
/// 这里刻意用 `UPDATE ... RETURNING` 而不是 `SELECT ... FOR UPDATE` + `UPDATE`：
/// 一条语句只有一个行锁，锁持有时间最短，且不会出现「读到旧值 → 写回」的窗口。
pub async fn bump_seq(conn: &mut PgConnection, channel_id: Uuid) -> Result<i64> {
    let r: Option<(i64,)> = sqlx::query_as(
        "UPDATE channels SET last_seq = last_seq + 1 WHERE id = $1 RETURNING last_seq",
    )
    .bind(channel_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;
    r.map(|x| x.0).ok_or(Error::NotFound)
}

/// 当前最大 seq，用于首次连接时给客户端一个起点。
pub async fn head_seq(pool: &PgPool, channel_id: Uuid) -> Result<i64> {
    let r: Option<(i64,)> = sqlx::query_as("SELECT last_seq FROM channels WHERE id = $1")
        .bind(channel_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Db)?;
    r.map(|x| x.0).ok_or(Error::NotFound)
}

/// 推进已读位置。**只有真的前进了才返回 `Some(新位置)`**。
///
/// 用 `WHERE last_read_seq < $3` 而不是 `GREATEST(...)`：后者会无条件
/// 写一遍——每次重发同一个位置都产生一次行更新（死元组、WAL、触发广播），
/// 而客户端重发同一个位置是常态（滚动、重连、切标签页）。
///
/// 返回 `None` 有两种情况：位置没有前进，或者他根本不是频道成员。
/// 两种都不需要广播，也不需要报错。
pub async fn set_read_seq(
    conn: &mut PgConnection,
    channel_id: Uuid,
    user_id: Uuid,
    seq: i64,
) -> Result<Option<i64>> {
    let r: Option<(i64,)> = sqlx::query_as(
        "UPDATE channel_members SET last_read_seq = $3
         WHERE channel_id = $1 AND user_id = $2 AND last_read_seq < $3
         RETURNING last_read_seq",
    )
    .bind(channel_id)
    .bind(user_id)
    .bind(seq)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.map(|x| x.0))
}

/// 权限判定需要的全部输入。
///
/// # 为什么要并行
///
/// 鉴权在**每条写请求**上都会跑一次。串行取 5 组数据（频道成员、公会成员、
/// 公会本体、角色表、频道覆盖）意味着 5 次网络往返，本机 PG 也要 1ms 上下，
/// 跨机房直接上到 10ms 量级——这部分开销会平摊到每一个「发消息」「发帖」
/// 请求上。
///
/// 这 5 个查询彼此没有依赖（`guild_id` 由调用方先查出频道行拿到），
/// 所以用 `try_join!` 一次性发出去，等的是最慢的那个，不是它们的和。
pub async fn perm_inputs(
    pool: &PgPool,
    channel_id: Uuid,
    user_id: Uuid,
    guild_id: Option<Uuid>,
) -> Result<PermInputs> {
    let q_member = async {
        let r: Option<(bool,)> = sqlx::query_as(
            "SELECT true FROM channel_members WHERE channel_id = $1 AND user_id = $2",
        )
        .bind(channel_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Db)?;
        Ok::<bool, Error>(r.is_some())
    };

    let q_guild_member = async {
        let Some(gid) = guild_id else {
            return Ok::<Vec<Uuid>, Error>(Vec::new());
        };
        let r: Option<(Vec<Uuid>,)> = sqlx::query_as(
            "SELECT role_ids FROM guild_members WHERE guild_id = $1 AND user_id = $2",
        )
        .bind(gid)
        .bind(user_id)
        .fetch_optional(pool)
        .await
        .map_err(Error::Db)?;
        Ok(r.map(|v| v.0).unwrap_or_default())
    };

    let q_guild = async {
        let Some(gid) = guild_id else {
            return Ok::<Option<Uuid>, Error>(None);
        };
        let owner: Option<(Uuid,)> = sqlx::query_as("SELECT owner_id FROM guilds WHERE id = $1")
            .bind(gid)
            .fetch_optional(pool)
            .await
            .map_err(Error::Db)?;
        Ok(owner.map(|o| o.0))
    };

    let q_roles = async {
        let Some(gid) = guild_id else {
            return Ok::<Vec<GuildRoleRow>, Error>(Vec::new());
        };
        sqlx::query_as::<_, GuildRoleRow>(
            r#"
            SELECT id, guild_id, name, color, permissions, position, is_default
            FROM guild_roles WHERE guild_id = $1
            "#,
        )
        .bind(gid)
        .fetch_all(pool)
        .await
        .map_err(Error::Db)
    };

    let q_overwrites = async {
        sqlx::query_as::<_, OverwriteRow>(
            r#"
            SELECT channel_id, target_type, target_id, allow, deny
            FROM channel_overwrites WHERE channel_id = $1
            "#,
        )
        .bind(channel_id)
        .fetch_all(pool)
        .await
        .map_err(Error::Db)
    };

    let (is_member, member_role_ids, guild_owner_id, roles, overwrites) =
        tokio::try_join!(q_member, q_guild_member, q_guild, q_roles, q_overwrites)?;

    Ok(PermInputs {
        guild_owner_id,
        member_role_ids,
        roles,
        is_channel_member: is_member,
        overwrites,
    })
}

pub async fn set_overwrite(
    pool: &PgPool,
    channel_id: Uuid,
    target_type: &str,
    target_id: Uuid,
    allow: i64,
    deny: i64,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO channel_overwrites (channel_id, target_type, target_id, allow, deny)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (channel_id, target_type, target_id)
        DO UPDATE SET allow = EXCLUDED.allow, deny = EXCLUDED.deny
        "#,
    )
    .bind(channel_id)
    .bind(target_type)
    .bind(target_id)
    .bind(allow)
    .bind(deny)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

pub async fn delete_overwrite(
    pool: &PgPool,
    channel_id: Uuid,
    target_type: &str,
    target_id: Uuid,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM channel_overwrites
         WHERE channel_id = $1 AND target_type = $2 AND target_id = $3",
    )
    .bind(channel_id)
    .bind(target_type)
    .bind(target_id)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 频道现有覆盖列表（给管理界面回显用）。
pub async fn overwrites_of(
    pool: &PgPool,
    channel_id: Uuid,
) -> Result<Vec<crate::models::OverwriteRow>> {
    sqlx::query_as::<_, crate::models::OverwriteRow>(
        r#"
        SELECT channel_id, target_type, target_id, allow, deny
        FROM channel_overwrites WHERE channel_id = $1
        ORDER BY target_type, target_id
        "#,
    )
    .bind(channel_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 组装权限上下文并解析最终位图。
///
/// 放在 db 层而不是 api 层，是因为**网关也要用**：WS 订阅频道时要判断
/// 「这个人能不能看这个频道」。判断逻辑只能有一份，复制一份出去迟早
/// 会出现两处不同步的 bug。
pub async fn permissions_for(
    pool: &PgPool,
    channel_id: Uuid,
    user_id: Uuid,
) -> Result<im_core::perm::Permissions> {
    use im_core::perm::{self, Overwrite, PermCtx, Permissions};

    let chan = get(pool, channel_id).await?;
    let inputs = perm_inputs(pool, channel_id, user_id, chan.guild_id).await?;

    let Some(_guild_id) = chan.guild_id else {
        // 不挂公会的频道（DM / 群聊）没有角色表，权限只能来自两处：
        // 建群的人，以及「是不是成员」。
        //
        // 建群者必须是全权，否则一个群聊建完就没人能踢人、改名了——
        // 这是早期版本的漏洞：`created_by` 只被当作审计字段，没有参与
        // 权限判定，结果群主和管理员一样只能发言。
        return Ok(if chan.created_by == Some(user_id) {
            Permissions::all()
        } else if inputs.is_channel_member {
            Permissions::DEFAULT_MEMBER
        } else {
            Permissions::empty()
        });
    };

    let everyone_role = inputs
        .roles
        .iter()
        .find(|r| r.is_default)
        .map(|r| Permissions::from_bits_truncate(r.permissions as u64))
        .unwrap_or_default();

    // 私有频道：`@everyone` 不打底。
    //
    // 注意这里只对**非成员**清空，而不是「把 @everyone 的 VIEW_CHANNEL 摘掉」。
    // 后者会留下「看不到频道、但能往里发消息」这种荒谬组合——SEND_MESSAGE
    // 是独立位，摘 VIEW_CHANNEL 摘不掉它。
    //
    // 清空之后，显式的角色/成员覆盖仍然会在 `resolve` 里被应用，
    // 所以「给审计角色开只读」这类需求依然成立。
    let everyone = if chan.is_private && !inputs.is_channel_member {
        Permissions::empty()
    } else {
        everyone_role
    };

    let member_roles: Vec<Permissions> = inputs
        .roles
        .iter()
        .filter(|r| inputs.member_role_ids.contains(&r.id))
        .map(|r| Permissions::from_bits_truncate(r.permissions as u64))
        .collect();

    let mut role_positions: Vec<(i32, Overwrite)> = Vec::new();
    let mut member_overwrite = None;
    for ow in &inputs.overwrites {
        let o = Overwrite {
            allow: Permissions::from_bits_truncate(ow.allow as u64),
            deny: Permissions::from_bits_truncate(ow.deny as u64),
        };
        match ow.target_type.as_str() {
            "role" => {
                if let Some(r) = inputs.roles.iter().find(|r| r.id == ow.target_id) {
                    if inputs.member_role_ids.contains(&r.id) {
                        role_positions.push((r.position, o));
                    }
                }
            }
            "member" if ow.target_id == user_id => member_overwrite = Some(o),
            _ => {}
        }
    }
    role_positions.sort_by_key(|(p, _)| *p);

    let ctx = PermCtx {
        is_owner: inputs.guild_owner_id == Some(user_id),
        everyone,
        member_roles,
        role_overwrites: role_positions.into_iter().map(|(_, o)| o).collect(),
        member_overwrite,
    };
    Ok(perm::resolve(&ctx))
}
