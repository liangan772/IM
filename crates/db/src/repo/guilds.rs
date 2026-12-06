//! 公会。
//!
//! 与频道的关系：公会持有角色与权限位图，频道挂在公会下并可以叠加
//! 频道级覆盖。所以「能不能在这个频道发言」需要三方输入：公会角色并集、
//! 频道覆盖、以及（证书层的）gate。前两者在这里取，gate 在 core 里算。

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use im_shared::{Error, Result};

use crate::models::{GuildMemberRow, GuildRoleRow, GuildRow};

pub struct NewGuild<'a> {
    pub id: Uuid,
    pub slug: &'a str,
    pub name: &'a str,
    pub owner_id: Uuid,
}

/// 建公会：公会行 + 默认角色 + 会长成员 + 审计日志，一个事务。
pub async fn create_with_owner(conn: &mut PgConnection, g: NewGuild<'_>) -> Result<GuildRow> {
    let row = sqlx::query_as::<_, GuildRow>(
        r#"
        INSERT INTO guilds (id, slug, name, owner_id, member_count)
        VALUES ($1, $2, $3, $4, 1)
        RETURNING id, slug, name, owner_id, icon_key, member_count, max_members, level, created_at
        "#,
    )
    .bind(g.id)
    .bind(g.slug)
    .bind(g.name)
    .bind(g.owner_id)
    .fetch_one(&mut *conn)
    .await
    .map_err(|e| {
        let err = Error::Db(e);
        if err.is_unique_violation() {
            Error::conflict("公会 slug 已被占用")
        } else {
            err
        }
    })?;

    // 默认角色：@everyone，位置最低，不能被删除
    let default_role = im_shared::id::new_id();
    sqlx::query(
        r#"
        INSERT INTO guild_roles (id, guild_id, name, color, permissions, position, is_default)
        VALUES ($1, $2, '@everyone', 0, $3, 0, true)
        "#,
    )
    .bind(default_role)
    .bind(g.id)
    .bind(im_core::perm::Permissions::DEFAULT_MEMBER.bits() as i64)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    sqlx::query(
        "INSERT INTO guild_members (guild_id, user_id, role_ids) VALUES ($1, $2, ARRAY[$3]::uuid[])",
    )
    .bind(g.id)
    .bind(g.owner_id)
    .bind(default_role)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    sqlx::query("UPDATE users SET guild_created_count = guild_created_count + 1 WHERE id = $1")
        .bind(g.owner_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;

    audit(
        conn,
        g.id,
        Some(g.owner_id),
        "guild.create",
        None,
        None,
        None,
    )
    .await?;

    Ok(row)
}

pub async fn by_id(pool: &PgPool, id: Uuid) -> Result<Option<GuildRow>> {
    sqlx::query_as::<_, GuildRow>(
        r#"
        SELECT id, slug, name, owner_id, icon_key, member_count, max_members, level, created_at
        FROM guilds WHERE id = $1 AND deleted_at IS NULL
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn by_slug(pool: &PgPool, slug: &str) -> Result<Option<GuildRow>> {
    sqlx::query_as::<_, GuildRow>(
        r#"
        SELECT id, slug, name, owner_id, icon_key, member_count, max_members, level, created_at
        FROM guilds WHERE lower(slug) = lower($1) AND deleted_at IS NULL
        "#,
    )
    .bind(slug)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn get(pool: &PgPool, id: Uuid) -> Result<GuildRow> {
    by_id(pool, id).await?.ok_or(Error::NotFound)
}

pub async fn member_of(
    pool: &PgPool,
    guild_id: Uuid,
    user_id: Uuid,
) -> Result<Option<GuildMemberRow>> {
    sqlx::query_as::<_, GuildMemberRow>(
        r#"
        SELECT guild_id, user_id, nick, role_ids, joined_at
        FROM guild_members WHERE guild_id = $1 AND user_id = $2
        "#,
    )
    .bind(guild_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

/// 公会成员列表，按入会时间升序（元老在前）。
pub async fn members_of(pool: &PgPool, guild_id: Uuid, limit: i64) -> Result<Vec<GuildMemberRow>> {
    sqlx::query_as::<_, GuildMemberRow>(
        r#"
        SELECT guild_id, user_id, nick, role_ids, joined_at
        FROM guild_members WHERE guild_id = $1
        ORDER BY joined_at
        LIMIT $2
        "#,
    )
    .bind(guild_id)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

pub async fn roles_of(pool: &PgPool, guild_id: Uuid) -> Result<Vec<GuildRoleRow>> {
    sqlx::query_as::<_, GuildRoleRow>(
        r#"
        SELECT id, guild_id, name, color, permissions, position, is_default
        FROM guild_roles WHERE guild_id = $1 ORDER BY position DESC
        "#,
    )
    .bind(guild_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 给定一批用户，返回其中**已经是公会成员**的那些。
///
/// 「批量加人前先验证每个人都在公会里」如果写成循环单查，N 个人就是 N 次
/// 往返；一条 `= ANY($2)` 只发一次，结果集直接和入参做差集就能报出
/// 「第几个人不是成员」。
pub async fn present_members(
    pool: &PgPool,
    guild_id: Uuid,
    user_ids: &[Uuid],
) -> Result<Vec<Uuid>> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "SELECT user_id FROM guild_members WHERE guild_id = $1 AND user_id = ANY($2)",
    )
    .bind(guild_id)
    .bind(user_ids)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;
    Ok(rows.into_iter().map(|r| r.0).collect())
}

/// 转让会长。
///
/// 三条约束都在库里或调用方显式检查，不做「静默什么都不改」：
/// 1. 新会长必须是成员（否则会造出一个「会长不在公会里」的状态）；
/// 2. 旧会长保留成员身份（`guild_members` 不动），只是失去 owner 短路；
/// 3. `owner_id` 是 `guilds` 表的列，改它就是唯一的真相变更点。
///
/// 不做「双方确认」流程：那需要一张待确认表与超时回收，而转让本身是
/// 会长单方面的处置权——和 Discord 一致。
pub async fn transfer_owner(
    conn: &mut PgConnection,
    guild_id: Uuid,
    from: Uuid,
    to: Uuid,
) -> Result<()> {
    if from == to {
        return Err(Error::invalid("不能转让给自己"));
    }

    let is_member: Option<(i32,)> =
        sqlx::query_as("SELECT 1 FROM guild_members WHERE guild_id = $1 AND user_id = $2")
            .bind(guild_id)
            .bind(to)
            .fetch_optional(&mut *conn)
            .await
            .map_err(Error::Db)?;
    if is_member.is_none() {
        return Err(Error::invalid("新会长必须是公会成员"));
    }

    // `AND owner_id = $3` 把「只有现任会长能转让」写进 WHERE：
    // 并发下两个请求同时转让时，第二个的 rows_affected 为 0，直接失败，
    // 不会出现「A 把公会转给 B，同时 A 又把它转给 C」。
    let r = sqlx::query("UPDATE guilds SET owner_id = $2 WHERE id = $1 AND owner_id = $3")
        .bind(guild_id)
        .bind(to)
        .bind(from)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Err(Error::Forbidden);
    }

    audit(
        conn,
        guild_id,
        Some(from),
        "guild.transfer",
        Some("user"),
        Some(&to.to_string()),
        None,
    )
    .await?;
    Ok(())
}

/// 解散公会。软删：`guilds.deleted_at` 置位，同时软删其下所有频道。
///
/// 为什么不物理删：`ON DELETE CASCADE` 会连带删掉角色、成员、审计日志和
/// 所有频道的消息。解散是「不再运营」，不是「销毁证据」——审计日志必须留下，
/// 否则事后追责无从查起。
///
/// 频道一并软删是因为网关与频道列表都以 `deleted_at IS NULL` 过滤，
/// 只删公会不删频道会留下「公会没了、频道还在列表里」的孤儿。
pub async fn soft_delete(conn: &mut PgConnection, guild_id: Uuid, by: Uuid) -> Result<()> {
    let r =
        sqlx::query("UPDATE guilds SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
            .bind(guild_id)
            .execute(&mut *conn)
            .await
            .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }

    sqlx::query(
        "UPDATE channels SET deleted_at = now() WHERE guild_id = $1 AND deleted_at IS NULL",
    )
    .bind(guild_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    audit(conn, guild_id, Some(by), "guild.delete", None, None, None).await?;
    Ok(())
}

/// 给频道换创建者（转让「群主」）。
///
/// 只对不挂公会的频道有意义：公会频道的管理权来自公会角色，`created_by`
/// 只是审计字段，转让它不会改变任何人的权限。接口层会拒绝那种调用，
/// 免得管理员误以为转让了频道。
pub async fn transfer_channel_owner(
    pool: &PgPool,
    channel_id: Uuid,
    from: Uuid,
    to: Uuid,
) -> Result<()> {
    if from == to {
        return Err(Error::invalid("不能转让给自己"));
    }
    let r = sqlx::query(
        "UPDATE channels SET created_by = $2
         WHERE id = $1 AND created_by = $3 AND deleted_at IS NULL",
    )
    .bind(channel_id)
    .bind(to)
    .bind(from)
    .execute(pool)
    .await
    .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Err(Error::Forbidden);
    }
    Ok(())
}
/// 某人所在的公会列表。用于「把公会里的公开频道并进频道列表」。
///
/// `LEFT JOIN` 而不是 `JOIN`：会长不一定是 `guild_members` 里的成员
/// （历史数据里建会只写了 owner_id 的场景），用 `OR g.owner_id = $1`
/// 兜住，否则会长会看不到自己的公会。
pub async fn list_for_user(pool: &PgPool, user_id: Uuid) -> Result<Vec<GuildRow>> {
    sqlx::query_as::<_, GuildRow>(
        r#"
        SELECT g.id, g.slug, g.name, g.owner_id, g.icon_key, g.member_count,
               g.max_members, g.level, g.created_at
        FROM guilds g
        LEFT JOIN guild_members m ON m.guild_id = g.id AND m.user_id = $1
        WHERE g.deleted_at IS NULL
          AND (m.user_id IS NOT NULL OR g.owner_id = $1)
        ORDER BY g.created_at
        LIMIT 100
        "#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .map_err(Error::Db)
}

/// 取单个角色，**必须带公会 ID**。
///
/// 不带公会过滤的 `role_by_id` 是提权漏洞的常见入口：调用方拿到一个
/// 别家的角色 ID，就能在本公会里对它做改动。所以这里签名里根本不给
/// 「只按角色 ID 查」的可能。
pub async fn role_in_guild(
    pool: &PgPool,
    guild_id: Uuid,
    role_id: Uuid,
) -> Result<Option<GuildRoleRow>> {
    sqlx::query_as::<_, GuildRoleRow>(
        r#"
        SELECT id, guild_id, name, color, permissions, position, is_default
        FROM guild_roles WHERE guild_id = $1 AND id = $2
        "#,
    )
    .bind(guild_id)
    .bind(role_id)
    .fetch_optional(pool)
    .await
    .map_err(Error::Db)
}

pub async fn max_position(pool: &PgPool, guild_id: Uuid) -> Result<i32> {
    let r: (Option<i32>,) =
        sqlx::query_as("SELECT max(position) FROM guild_roles WHERE guild_id = $1")
            .bind(guild_id)
            .fetch_one(pool)
            .await
            .map_err(Error::Db)?;
    Ok(r.0.unwrap_or(0))
}

pub struct NewRole<'a> {
    pub id: Uuid,
    pub guild_id: Uuid,
    pub name: &'a str,
    pub color: i32,
    pub permissions: i64,
    pub position: i32,
}

pub async fn create_role(conn: &mut PgConnection, r: NewRole<'_>) -> Result<GuildRoleRow> {
    sqlx::query_as::<_, GuildRoleRow>(
        r#"
        INSERT INTO guild_roles (id, guild_id, name, color, permissions, position, is_default)
        VALUES ($1, $2, $3, $4, $5, $6, false)
        RETURNING id, guild_id, name, color, permissions, position, is_default
        "#,
    )
    .bind(r.id)
    .bind(r.guild_id)
    .bind(r.name)
    .bind(r.color)
    .bind(r.permissions)
    .bind(r.position)
    .fetch_one(&mut *conn)
    .await
    .map_err(Error::Db)
}

/// 改角色。只更新传了值的字段。
///
/// 用 `COALESCE($n, 列)` 而不是在 Rust 里拼 SQL：拼 SQL 会让「哪些字段
/// 被改了」取决于字符串拼接顺序，而 `COALESCE` 的语义是「None 就不动」，
/// 一眼能看懂，也不会有注入面。
pub async fn update_role(
    conn: &mut PgConnection,
    guild_id: Uuid,
    role_id: Uuid,
    name: Option<&str>,
    color: Option<i32>,
    permissions: Option<i64>,
    position: Option<i32>,
) -> Result<GuildRoleRow> {
    sqlx::query_as::<_, GuildRoleRow>(
        r#"
        UPDATE guild_roles
        SET name        = COALESCE($3, name),
            color       = COALESCE($4, color),
            permissions = COALESCE($5, permissions),
            position    = COALESCE($6, position)
        WHERE guild_id = $1 AND id = $2
        RETURNING id, guild_id, name, color, permissions, position, is_default
        "#,
    )
    .bind(guild_id)
    .bind(role_id)
    .bind(name)
    .bind(color)
    .bind(permissions)
    .bind(position)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?
    .ok_or(Error::NotFound)
}

/// 删角色。两步必须在同一事务里：
/// 1. 从 `guild_members.role_ids` 里删掉（`array_remove` 会把所有出现都删掉）；
/// 2. 删角色行。
///
/// 顺序不能反。先删角色行的话，成员身上的那个 UUID 就成了悬空引用——
/// 权限解析时 `roles.iter().find(id)` 找不到，成员会**静默失去**这个角色
/// 的全部权限，而管理员在界面上看不出任何异常。
pub async fn delete_role(conn: &mut PgConnection, guild_id: Uuid, role_id: Uuid) -> Result<()> {
    sqlx::query(
        "UPDATE guild_members SET role_ids = array_remove(role_ids, $2) WHERE guild_id = $1",
    )
    .bind(guild_id)
    .bind(role_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    // is_default 的角色（@everyone）不允许删除。用 WHERE 挡住而不是先查
    // 再删，避免「查完到这里之间角色被别人改了」的窗口。
    let r = sqlx::query(
        "DELETE FROM guild_roles WHERE guild_id = $1 AND id = $2 AND is_default = false",
    )
    .bind(guild_id)
    .bind(role_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Err(Error::invalid("@everyone 角色不可删除，或角色不存在"));
    }
    Ok(())
}

/// 覆盖式设置成员角色。
///
/// 传空数组等于「清空所有角色」，这和「不改动」是两件事，所以这里刻意
/// 不用 Option：接口语义就是「这是他的完整角色集合」。
pub async fn set_member_roles(
    conn: &mut PgConnection,
    guild_id: Uuid,
    user_id: Uuid,
    role_ids: &[Uuid],
) -> Result<()> {
    let r =
        sqlx::query("UPDATE guild_members SET role_ids = $3 WHERE guild_id = $1 AND user_id = $2")
            .bind(guild_id)
            .bind(user_id)
            .bind(role_ids)
            .execute(&mut *conn)
            .await
            .map_err(Error::Db)?;

    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    Ok(())
}

/// 加成员。上限检查用 `UPDATE ... WHERE member_count < max_members` 在库里做，
/// 不做「先查再插」——两个并发加入会同时通过检查把公会撑爆。
pub async fn add_member(conn: &mut PgConnection, guild_id: Uuid, user_id: Uuid) -> Result<()> {
    if is_banned(conn, guild_id, user_id).await? {
        return Err(Error::Forbidden);
    }

    let bumped = sqlx::query(
        "UPDATE guilds SET member_count = member_count + 1
         WHERE id = $1 AND member_count < max_members",
    )
    .bind(guild_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    if bumped.rows_affected() == 0 {
        return Err(Error::conflict("公会成员已满或公会不存在"));
    }

    sqlx::query(
        "INSERT INTO guild_members (guild_id, user_id) VALUES ($1, $2)
         ON CONFLICT (guild_id, user_id) DO NOTHING",
    )
    .bind(guild_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;

    audit(
        conn,
        guild_id,
        Some(user_id),
        "guild.member.join",
        None,
        None,
        None,
    )
    .await?;
    Ok(())
}

pub async fn remove_member(conn: &mut PgConnection, guild_id: Uuid, user_id: Uuid) -> Result<()> {
    let r = sqlx::query("DELETE FROM guild_members WHERE guild_id = $1 AND user_id = $2")
        .bind(guild_id)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    if r.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    // member_count 只减到 0 为止，防止历史脏数据把它减成负数
    sqlx::query("UPDATE guilds SET member_count = GREATEST(member_count - 1, 0) WHERE id = $1")
        .bind(guild_id)
        .execute(&mut *conn)
        .await
        .map_err(Error::Db)?;
    audit(
        conn,
        guild_id,
        Some(user_id),
        "guild.member.leave",
        None,
        None,
        None,
    )
    .await?;
    Ok(())
}

pub async fn is_banned(conn: &mut PgConnection, guild_id: Uuid, user_id: Uuid) -> Result<bool> {
    let r: Option<(i32,)> = sqlx::query_as(
        r#"
        SELECT 1 FROM guild_bans
        WHERE guild_id = $1 AND user_id = $2 AND (until IS NULL OR until > now())
        "#,
    )
    .bind(guild_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(r.is_some())
}

pub async fn ban(
    pool: &PgPool,
    guild_id: Uuid,
    user_id: Uuid,
    reason: &str,
    banned_by: Uuid,
    until: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    let mut tx = pool.begin().await.map_err(Error::Db)?;
    sqlx::query(
        r#"
        INSERT INTO guild_bans (guild_id, user_id, reason, banned_by, until)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (guild_id, user_id)
        DO UPDATE SET reason = EXCLUDED.reason, banned_by = EXCLUDED.banned_by, until = EXCLUDED.until
        "#,
    )
    .bind(guild_id)
    .bind(user_id)
    .bind(reason)
    .bind(banned_by)
    .bind(until)
    .execute(&mut *tx)
    .await
    .map_err(Error::Db)?;

    // 封禁同时踢出公会
    sqlx::query("DELETE FROM guild_members WHERE guild_id = $1 AND user_id = $2")
        .bind(guild_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await
        .map_err(Error::Db)?;

    sqlx::query(
        "UPDATE guilds SET member_count = GREATEST(member_count - 1, 0)
         WHERE id = $1 AND EXISTS (SELECT 1 FROM guild_bans WHERE guild_id = $1 AND user_id = $2)",
    )
    .bind(guild_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .map_err(Error::Db)?;

    audit(
        &mut tx,
        guild_id,
        Some(banned_by),
        "guild.member.ban",
        Some("user"),
        Some(&user_id.to_string()),
        None,
    )
    .await?;
    tx.commit().await.map_err(Error::Db)?;
    Ok(())
}

pub async fn create_invite(
    pool: &PgPool,
    code: &str,
    guild_id: Uuid,
    inviter_id: Uuid,
    max_uses: i32,
    expires_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO guild_invites (code, guild_id, inviter_id, max_uses, expires_at)
        VALUES ($1, $2, $3, $4, $5)
        "#,
    )
    .bind(code)
    .bind(guild_id)
    .bind(inviter_id)
    .bind(max_uses)
    .bind(expires_at)
    .execute(pool)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 使用邀请码。`max_uses = 0` 表示不限次数。
/// 用 `uses < max_uses OR max_uses = 0` 在库里做原子扣减，避免并发超额。
pub async fn consume_invite(conn: &mut PgConnection, code: &str) -> Result<Uuid> {
    let r: Option<(Uuid,)> = sqlx::query_as(
        r#"
        UPDATE guild_invites
        SET uses = uses + 1
        WHERE code = $1
          AND (max_uses = 0 OR uses < max_uses)
          AND (expires_at IS NULL OR expires_at > now())
        RETURNING guild_id
        "#,
    )
    .bind(code)
    .fetch_optional(&mut *conn)
    .await
    .map_err(Error::Db)?;

    r.map(|x| x.0)
        .ok_or_else(|| Error::invalid("邀请码无效、已用尽或已过期"))
}

/// 审计日志。所有改公会状态的动作都要写，否则出了事查不到是谁干的。
pub async fn audit(
    conn: &mut PgConnection,
    guild_id: Uuid,
    actor_id: Option<Uuid>,
    action: &str,
    target_type: Option<&str>,
    target_id: Option<&str>,
    diff: Option<&serde_json::Value>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO guild_audit_logs (guild_id, actor_id, action, target_type, target_id, diff)
        VALUES ($1, $2, $3, $4, $5, $6)
        "#,
    )
    .bind(guild_id)
    .bind(actor_id)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(diff)
    .execute(&mut *conn)
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 审计日志的一行。用命名结构体而不是七元组：七个位置里有两个
/// `Option<String>`，元组写反了编译器不会报，只会让「target_type」
/// 显示成「target_id」。
#[derive(sqlx::FromRow)]
struct AuditRow {
    id: i64,
    actor_id: Option<Uuid>,
    action: String,
    target_type: Option<String>,
    target_id: Option<String>,
    diff: Option<serde_json::Value>,
    created_at: chrono::DateTime<chrono::Utc>,
}

pub async fn audit_log(
    pool: &PgPool,
    guild_id: Uuid,
    limit: i64,
) -> Result<Vec<serde_json::Value>> {
    let rows = sqlx::query_as::<_, AuditRow>(
        r#"
        SELECT id, actor_id, action, target_type, target_id, diff, created_at
        FROM guild_audit_logs WHERE guild_id = $1 ORDER BY id DESC LIMIT $2
        "#,
    )
    .bind(guild_id)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await
    .map_err(Error::Db)?;

    Ok(rows
        .into_iter()
        .map(|r| {
            serde_json::json!({
                "id": r.id,
                "actor_id": r.actor_id,
                "action": r.action,
                "target_type": r.target_type,
                "target_id": r.target_id,
                "diff": r.diff,
                "at": r.created_at.timestamp_millis(),
            })
        })
        .collect())
}
