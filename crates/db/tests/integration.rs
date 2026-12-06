//! 集成测试：全部 SQL 在一个真实 PostgreSQL 上跑一遍。
//!
//! # 为什么必须有这个文件
//!
//! 仓储层用的是 `query_as::<_, Row>("...")` 运行时绑定——**列名写错编译期
//! 不报错**。`SELECT id, guild_id` 笔误成 `SELECT id, guildid` 时，代码照样
//! 编译通过，第一次请求才 500。单元测试用的是内存后端，覆盖不到 SQL。
//!
//! 所以这份测试的唯一职责是：**把每一条 SQL 至少执行一次**，让数据库去
//! 校验列名、类型、约束。
//!
//! # 怎么跑
//!
//! ```bash
//! export IM_TEST_DATABASE_URL='postgres://im:impass@localhost:5432/im_test'
//! cargo test -p im-db -- --ignored --test-threads=1
//! ```
//!
//! 默认 `#[ignore]`：没有真库的环境（CI 的 lint 阶段、开发者的笔记本）不该
//! 因为缺一个服务就红一片。也正因为如此，**这些测试在本仓库的常规验证里
//! 没有被执行过**——`cargo test --workspace` 不会覆盖它们。这是诚实的缺口，
//! 不是「跑过了但没写进文档」。
//!
//! # 隔离方式
//!
//! 每个测试建一个随机 schema，`search_path` 指过去，迁移跑在里面。这样
//! 测试之间互不干扰、可并行、跑完不留垃圾（schema 可以留着排查，也可以
//! 手动 drop）。共用一个 schema 再靠事务回滚更省事，但跨测试的并发会互相
//! 看到对方的数据，「唯一约束冲突」这类断言就没法写。

use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;

use im_db::repo;

/// 建一个隔离 schema 并跑完迁移。没有 `IM_TEST_DATABASE_URL` 时返回 `None`，
/// 测试直接跳过（并打印一行提示，免得「跑过了但什么都没测」）。
async fn setup(label: &str) -> Option<PgPool> {
    let Ok(url) = std::env::var("IM_TEST_DATABASE_URL") else {
        eprintln!("跳过 {label}：未设置 IM_TEST_DATABASE_URL");
        return None;
    };

    let schema = format!("it_{}", Uuid::now_v7().simple());
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("连接测试库失败");
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .expect("建 schema 失败");

    let ddl = format!("SET search_path TO {schema}");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(move |conn, _meta| {
            let ddl = ddl.clone();
            Box::pin(async move {
                sqlx::query(&ddl).execute(conn).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await
        .expect("连接隔离 schema 失败");

    sqlx::migrate!("../../migrations")
        .run(&pool)
        .await
        .expect("迁移失败（schema 定义有问题会在这里暴露）");

    println!("{label}: schema = {schema}");
    Some(pool)
}

// ---------------------------------------------------------------------------
// 身份 / 频道 / 消息 / outbox
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "需要真实 PostgreSQL：IM_TEST_DATABASE_URL"]
async fn identity_channels_messages_roundtrip() {
    let Some(pool) = setup("identity").await else {
        return;
    };

    // --- 用户 ---
    let uid = Uuid::now_v7();
    let handle = format!("u{}", uid.simple());
    let user = repo::users::create(
        &pool,
        repo::users::NewUser {
            id: uid,
            handle: &handle,
            email: &format!("{handle}@example.com"),
            password_hash: "argon2-hash-placeholder",
            display_name: "测试用户",
        },
    )
    .await
    .expect("建用户");
    assert_eq!(user.id, uid);
    assert_eq!(user.status, "active");

    assert!(repo::users::by_handle(&pool, &handle)
        .await
        .unwrap()
        .is_some());
    assert!(
        repo::users::by_email(&pool, &format!("{handle}@example.com"))
            .await
            .unwrap()
            .is_some()
    );
    assert!(repo::users::is_active(&pool, uid).await.unwrap());

    // 改资料：昵称 + 清空头像（空串语义）
    let updated = repo::users::update_profile(&pool, uid, Some("新昵称"), Some(""))
        .await
        .expect("改资料");
    assert_eq!(updated.display_name, "新昵称");
    assert_eq!(updated.avatar_key, None, "空串应当把头像清成 NULL");

    // 重名必须冲突而不是静默覆盖
    let uid2 = Uuid::now_v7();
    repo::users::create(
        &pool,
        repo::users::NewUser {
            id: uid2,
            handle: &format!("v{}", uid2.simple()),
            email: &format!("v{}@example.com", uid2.simple()),
            password_hash: "x",
            display_name: "第二人",
        },
    )
    .await
    .expect("建第二个用户");
    let clash = repo::users::set_handle(&pool, uid2, &handle).await;
    assert!(clash.is_err(), "handle 唯一约束必须生效");

    // --- 会话 ---
    let sid = Uuid::now_v7();
    repo::users::create_session(
        &pool,
        sid,
        uid,
        "deadbeef",
        None,
        None,
        chrono::Utc::now() + chrono::Duration::days(1),
    )
    .await
    .expect("建会话");
    let s = repo::users::session_by_hash(&pool, "deadbeef")
        .await
        .unwrap()
        .expect("会话应可查出");
    assert_eq!(s.user_id, uid);
    repo::users::revoke_session(&pool, sid)
        .await
        .expect("吊销会话");

    // --- 频道 ---
    let cid = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let chan = repo::channels::create(
        &mut tx,
        repo::channels::NewChannel {
            id: cid,
            guild_id: None,
            kind: "group",
            name: "测试群",
            topic: "",
            created_by: uid,
            is_private: true,
        },
    )
    .await
    .expect("建频道");
    tx.commit().await.unwrap();
    assert!(chan.is_private);
    assert_eq!(chan.last_seq, 0);

    let mut tx = pool.begin().await.unwrap();
    repo::channels::add_members(&mut tx, cid, &[uid, uid2])
        .await
        .expect("批量加成员");
    tx.commit().await.unwrap();

    assert!(repo::channels::is_member(&pool, cid, uid).await.unwrap());
    assert_eq!(
        repo::channels::members_of(&pool, cid).await.unwrap().len(),
        2
    );
    assert_eq!(
        repo::channels::list_for_user(&pool, uid)
            .await
            .unwrap()
            .len(),
        1
    );

    // 群聊的权力结构：创建者全权，普通成员只有默认位
    let owner_perms = repo::channels::permissions_for(&pool, cid, uid)
        .await
        .expect("创建者权限");
    assert!(owner_perms.contains(im_core::perm::Permissions::MANAGE_CHANNELS));
    let member_perms = repo::channels::permissions_for(&pool, cid, uid2)
        .await
        .expect("成员权限");
    assert!(!member_perms.contains(im_core::perm::Permissions::MANAGE_CHANNELS));

    // --- 消息 + outbox：一个事务 ---
    let client_msg_id = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let seq = repo::channels::bump_seq(&mut tx, cid).await.expect("取号");
    assert_eq!(seq, 1);
    let appended = repo::messages::append(
        &mut tx,
        repo::messages::NewMessage {
            channel_id: cid,
            sender_id: uid,
            kind: "text",
            content: serde_json::json!({"text": "集成测试消息"}),
            reply_to: None,
            client_msg_id,
            mentions: &[uid2],
        },
    )
    .await
    .expect("写消息");
    repo::messages::record_decision(
        &mut tx,
        repo::messages::DecisionRecord {
            trace_id: Uuid::now_v7(),
            subject_type: "user",
            subject_id: Some(uid),
            action: "message.create",
            facts: &serde_json::json!({"rate.msg_1m": 1}),
            hits: &serde_json::json!([]),
            score: 0,
            decision: "allow",
            ruleset_version: 1,
            latency_us: 42,
        },
    )
    .await
    .expect("写风控判决");
    tx.commit().await.unwrap();

    assert_eq!(appended.seq, 1);

    let by_client = repo::messages::by_client_id(&pool, cid, client_msg_id)
        .await
        .unwrap()
        .expect("按幂等键应能查到");
    assert_eq!(by_client.id, appended.id);

    assert_eq!(
        repo::messages::list_after(&pool, cid, 0, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo::messages::list_before(&pool, cid, seq + 1, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo::messages::list_seqs(&pool, cid, &[seq])
            .await
            .unwrap()
            .len(),
        1
    );

    // LIKE 搜索：转义生效，`%` 不能命中全部
    assert_eq!(
        repo::messages::search(&pool, cid, "集成", 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo::messages::search(&pool, cid, "%", 10)
            .await
            .unwrap()
            .len(),
        0,
        "裸百分号必须被当成字面量"
    );

    // --- 已读：只有前进才返回 Some ---
    let mut tx = pool.begin().await.unwrap();
    let advanced = repo::channels::set_read_seq(&mut tx, cid, uid2, 1)
        .await
        .unwrap();
    assert_eq!(advanced, Some(1));
    let same = repo::channels::set_read_seq(&mut tx, cid, uid2, 0)
        .await
        .unwrap();
    assert_eq!(same, None, "往回拨必须不生效");
    tx.commit().await.unwrap();

    // --- 编辑 / 撤回 ---
    let mut tx = pool.begin().await.unwrap();
    repo::messages::edit(&mut tx, cid, seq, uid, &serde_json::json!({"text": "改过"}))
        .await
        .expect("编辑");
    tx.commit().await.unwrap();

    let edited = repo::messages::by_seq(&pool, cid, seq)
        .await
        .unwrap()
        .expect("消息还在");
    assert!(edited.edited_at.is_some(), "编辑必须打上时间戳");
    assert_eq!(edited.content["text"], "改过");

    let mut tx = pool.begin().await.unwrap();
    repo::messages::soft_delete(&mut tx, cid, seq)
        .await
        .expect("撤回");
    tx.commit().await.unwrap();

    // --- outbox ---
    let pending = repo::outbox::pending_count(&pool).await.unwrap();
    assert!(
        pending >= 3,
        "消息新增/编辑/撤回各写了一条 outbox，实得 {pending}"
    );

    let mut tx = pool.begin().await.unwrap();
    let batch = repo::outbox::claim(&mut tx, 10).await.expect("认领");
    assert!(!batch.is_empty());
    for row in &batch {
        repo::outbox::mark_published(&mut tx, row.id).await.unwrap();
    }
    repo::outbox::quarantine(&mut tx, 10).await.unwrap();
    tx.commit().await.unwrap();

    // 认领过的都标成已发布了，队列应当归零
    assert_eq!(repo::outbox::pending_count(&pool).await.unwrap(), 0);

    // --- 频道改名 / 软删 ---
    let renamed = repo::channels::update_channel(&pool, cid, Some("改名后"), None, Some(false))
        .await
        .expect("改频道");
    assert_eq!(renamed.name, "改名后");
    assert!(!renamed.is_private);

    repo::channels::soft_delete(&pool, cid)
        .await
        .expect("软删频道");
    assert!(repo::channels::by_id(&pool, cid).await.unwrap().is_none());
}

// ---------------------------------------------------------------------------
// 公会 / 角色 / 成员 / 审计 / 转让 / 解散
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "需要真实 PostgreSQL：IM_TEST_DATABASE_URL"]
async fn guilds_roles_and_lifecycle() {
    let Some(pool) = setup("guilds").await else {
        return;
    };

    let owner = Uuid::now_v7();
    let member = Uuid::now_v7();
    for (id, tag) in [(owner, "o"), (member, "m")] {
        repo::users::create(
            &pool,
            repo::users::NewUser {
                id,
                handle: &format!("{tag}{}", id.simple()),
                email: &format!("{tag}{}@example.com", id.simple()),
                password_hash: "x",
                display_name: "测试",
            },
        )
        .await
        .expect("建用户");
    }

    // --- 建会：公会 + @everyone + 会长成员 + 审计，一个事务 ---
    let gid = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let guild = repo::guilds::create_with_owner(
        &mut tx,
        repo::guilds::NewGuild {
            id: gid,
            slug: &format!("g{}", gid.simple()),
            name: "集成测试公会",
            owner_id: owner,
        },
    )
    .await
    .expect("建公会");
    tx.commit().await.unwrap();
    assert_eq!(guild.owner_id, owner);
    assert_eq!(guild.member_count, 1);

    let roles = repo::guilds::roles_of(&pool, gid).await.expect("查角色");
    let everyone = roles
        .iter()
        .find(|r| r.is_default)
        .expect("@everyone 必须存在");
    assert_eq!(everyone.position, 0);

    // --- 角色 CRUD ---
    let rid = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    let role = repo::guilds::create_role(
        &mut tx,
        repo::guilds::NewRole {
            id: rid,
            guild_id: gid,
            name: "moderator",
            color: 0x00ff00,
            permissions: (im_core::perm::Permissions::MANAGE_MESSAGES
                | im_core::perm::Permissions::KICK_MEMBERS)
                .bits() as i64,
            position: 1,
        },
    )
    .await
    .expect("建角色");
    tx.commit().await.unwrap();
    assert_eq!(role.position, 1);
    assert_eq!(repo::guilds::max_position(&pool, gid).await.unwrap(), 1);

    assert!(repo::guilds::role_in_guild(&pool, gid, rid)
        .await
        .unwrap()
        .is_some());
    // 跨公会取角色必须取不到（这是提权防护的底层保证）
    assert!(repo::guilds::role_in_guild(&pool, Uuid::now_v7(), rid)
        .await
        .unwrap()
        .is_none());

    let mut tx = pool.begin().await.unwrap();
    let renamed = repo::guilds::update_role(
        &mut tx,
        gid,
        rid,
        Some("版主"),
        Some(0xff0000),
        None,
        Some(2),
    )
    .await
    .expect("改角色");
    tx.commit().await.unwrap();
    assert_eq!(renamed.name, "版主");
    assert_eq!(renamed.position, 2);

    // --- 成员：加入 + 分配角色 ---
    let mut tx = pool.begin().await.unwrap();
    repo::guilds::add_member(&mut tx, gid, member)
        .await
        .expect("入会");
    repo::guilds::set_member_roles(&mut tx, gid, member, &[rid])
        .await
        .expect("分配角色");
    tx.commit().await.unwrap();

    let m = repo::guilds::member_of(&pool, gid, member)
        .await
        .unwrap()
        .expect("成员应可查出");
    assert_eq!(m.role_ids, vec![rid]);
    assert_eq!(
        repo::guilds::members_of(&pool, gid, 10)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        repo::guilds::present_members(&pool, gid, &[member, Uuid::now_v7()])
            .await
            .unwrap()
            .len(),
        1
    );

    // --- 审计 ---
    let logs = repo::guilds::audit_log(&pool, gid, 20)
        .await
        .expect("查审计");
    assert!(!logs.is_empty());

    // --- 转让：新会长必须是成员 ---
    let mut tx = pool.begin().await.unwrap();
    let err = repo::guilds::transfer_owner(&mut tx, gid, owner, Uuid::now_v7()).await;
    assert!(err.is_err(), "不能把公会转让给非成员");
    tx.rollback().await.ok();

    let mut tx = pool.begin().await.unwrap();
    repo::guilds::transfer_owner(&mut tx, gid, owner, member)
        .await
        .expect("转让给成员");
    tx.commit().await.unwrap();
    assert_eq!(
        repo::guilds::get(&pool, gid).await.unwrap().owner_id,
        member
    );

    // --- 私域频道 + 覆盖 ---
    let cid = Uuid::now_v7();
    let mut tx = pool.begin().await.unwrap();
    repo::channels::create(
        &mut tx,
        repo::channels::NewChannel {
            id: cid,
            guild_id: Some(gid),
            kind: "text",
            name: "管理频道",
            topic: "",
            created_by: member,
            is_private: true,
        },
    )
    .await
    .expect("建公会频道");
    tx.commit().await.unwrap();

    repo::channels::set_overwrite(
        &pool,
        cid,
        "role",
        everyone.id,
        im_core::perm::Permissions::VIEW_CHANNEL.bits() as i64,
        0,
    )
    .await
    .expect("设角色覆盖");
    assert_eq!(
        repo::channels::overwrites_of(&pool, cid)
            .await
            .unwrap()
            .len(),
        1
    );
    repo::channels::delete_overwrite(&pool, cid, "role", everyone.id)
        .await
        .expect("删覆盖");
    assert_eq!(
        repo::channels::overwrites_of(&pool, cid)
            .await
            .unwrap()
            .len(),
        0
    );

    // --- 删角色：必须同时从成员身上摘掉 ---
    let mut tx = pool.begin().await.unwrap();
    repo::guilds::delete_role(&mut tx, gid, rid)
        .await
        .expect("删角色");
    tx.commit().await.unwrap();
    let m = repo::guilds::member_of(&pool, gid, member)
        .await
        .unwrap()
        .expect("成员还在");
    assert!(m.role_ids.is_empty(), "删角色后成员身上不能留悬空 UUID");

    // @everyone 不可删
    let mut tx = pool.begin().await.unwrap();
    assert!(
        repo::guilds::delete_role(&mut tx, gid, everyone.id)
            .await
            .is_err(),
        "@everyone 必须删不掉"
    );
    tx.rollback().await.ok();

    // --- 邀请码 + 封禁 ---
    let code = format!("c{}", gid.simple());
    repo::guilds::create_invite(&pool, &code, gid, member, 1, None)
        .await
        .expect("建邀请");
    let mut tx = pool.begin().await.unwrap();
    let consumed = repo::guilds::consume_invite(&mut tx, &code)
        .await
        .expect("用邀请");
    assert_eq!(consumed, gid);
    tx.commit().await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    assert!(
        repo::guilds::consume_invite(&mut tx, &code).await.is_err(),
        "max_uses=1 用第二次必须失败"
    );
    tx.rollback().await.ok();

    repo::guilds::ban(&pool, gid, owner, "test", member, None)
        .await
        .expect("封禁");
    let mut tx = pool.begin().await.unwrap();
    assert!(repo::guilds::is_banned(&mut tx, gid, owner).await.unwrap());
    tx.rollback().await.ok();
    assert!(repo::guilds::member_of(&pool, gid, owner)
        .await
        .unwrap()
        .is_none());

    // --- 解散：软删公会 + 其下频道 ---
    let mut tx = pool.begin().await.unwrap();
    repo::guilds::soft_delete(&mut tx, gid, member)
        .await
        .expect("解散");
    tx.commit().await.unwrap();
    assert!(repo::guilds::by_id(&pool, gid).await.unwrap().is_none());
    assert!(
        repo::channels::by_id(&pool, cid).await.unwrap().is_none(),
        "解散公会必须一并软删频道，否则会留下孤儿"
    );
    // 审计日志必须还在：解散不是销毁证据
    assert!(!repo::guilds::audit_log(&pool, gid, 20)
        .await
        .unwrap()
        .is_empty());
}

// ---------------------------------------------------------------------------
// 社区 / 证书 / 风控
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "需要真实 PostgreSQL：IM_TEST_DATABASE_URL"]
async fn posts_certs_and_risk() {
    let Some(pool) = setup("content").await else {
        return;
    };

    let uid = Uuid::now_v7();
    repo::users::create(
        &pool,
        repo::users::NewUser {
            id: uid,
            handle: &format!("p{}", uid.simple()),
            email: &format!("p{}@example.com", uid.simple()),
            password_hash: "x",
            display_name: "作者",
        },
    )
    .await
    .expect("建用户");

    // --- 社区 + 帖子 ---
    let community = Uuid::now_v7();
    repo::posts::create_community(
        &pool,
        community,
        &format!("c{}", community.simple()),
        "测试社区",
        uid,
    )
    .await
    .expect("建社区");
    assert!(repo::posts::community_exists(&pool, community)
        .await
        .unwrap());
    assert_eq!(
        repo::posts::community_owner(&pool, community)
            .await
            .unwrap(),
        Some(uid)
    );

    let post = repo::posts::create(
        &pool,
        repo::posts::NewPost {
            id: Uuid::now_v7(),
            community_id: community,
            author_id: uid,
            title: "第一篇",
            body_md: "正文内容 about deployment",
        },
    )
    .await
    .expect("发帖");
    assert_eq!(post.like_count, 0);

    assert_eq!(
        repo::posts::feed(&pool, community, None, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        repo::posts::hot(&pool, community, 10).await.unwrap().len(),
        1
    );
    // 帖子搜索走 tsvector('simple')：英文关键词必须命中
    assert_eq!(
        repo::posts::search(&pool, community, "deployment", 10)
            .await
            .unwrap()
            .len(),
        1
    );

    let mut tx = pool.begin().await.unwrap();
    let first = repo::posts::like(&mut tx, post.id, uid)
        .await
        .expect("点赞");
    assert!(first, "第一次点赞应当返回 true");
    let again = repo::posts::like(&mut tx, post.id, uid)
        .await
        .expect("重复点赞");
    assert!(!again, "重复点赞必须幂等且不再加计数");
    tx.commit().await.unwrap();

    let mut tx = pool.begin().await.unwrap();
    let comment = repo::posts::create_comment(
        &mut tx,
        repo::posts::NewComment {
            id: Uuid::now_v7(),
            post_id: post.id,
            author_id: uid,
            parent_id: None,
            body_md: "第一条评论",
        },
    )
    .await
    .expect("评论");
    tx.commit().await.unwrap();
    assert_eq!(
        repo::posts::comments_of(&pool, post.id, 10)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(comment.post_id, post.id);

    repo::posts::set_status(&pool, post.id, "taken_down")
        .await
        .expect("下架");
    assert_eq!(
        repo::posts::feed(&pool, community, None, 10)
            .await
            .unwrap()
            .len(),
        0,
        "下架的帖子不该出现在时间线"
    );
    repo::posts::take_down(&pool, post.id)
        .await
        .expect("下架（另一条路径）");

    // --- 证书 ---
    let cert_code = format!("CERT{}", &Uuid::now_v7().simple().to_string()[..8]);
    let mut tx = pool.begin().await.unwrap();
    let cert = repo::certs::issue(
        &mut tx,
        repo::certs::NewCert {
            id: Uuid::now_v7(),
            code: &cert_code,
            kind: "charter",
            template_id: None,
            guild_id: Uuid::now_v7(),
            holder_user_id: uid,
            snapshot: serde_json::json!({"title": "测试证书"}),
            expires_at: None,
            signature: "sig",
            key_id: "k1",
            payload_sha256: "hash",
        },
    )
    .await
    .expect("签发证书");
    tx.commit().await.unwrap();
    assert_eq!(cert.code, cert_code);

    assert!(repo::certs::by_code(&pool, &cert_code)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        repo::certs::list_for_holder(&pool, uid)
            .await
            .unwrap()
            .len(),
        1
    );

    let mut tx = pool.begin().await.unwrap();
    repo::certs::revoke(&mut tx, cert.id, uid, "测试吊销")
        .await
        .expect("吊销");
    tx.commit().await.unwrap();
    let revoked = repo::certs::by_code(&pool, &cert_code)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(revoked.status, "revoked");

    // --- 风控规则加载 ---
    let rules = repo::risk::load_rules(&pool).await.expect("加载规则");
    assert_eq!(rules.len(), 5, "0003 迁移种了 5 条规则");
    let th = repo::risk::load_thresholds(&pool).await.expect("加载阈值");
    assert!(th.validate().is_ok());
    assert_eq!(repo::risk::latest_version(&pool).await.unwrap(), 1);

    // 规则集的 enabled 过滤：关掉一条后应当只剩 4 条
    repo::risk::upsert_rule(
        &pool,
        repo::risk::UpsertRule {
            scope: "message.create",
            key: "msg.flood.10s",
            priority: 10,
            expr: serde_json::json!({"fact": "rate.msg_10s", "op": "gte", "value": 10}),
            score: 45,
            reason: "FLOOD_10S",
            hard_deny: false,
            stop: false,
            canary_pct: 0,
            requires: &["rate.msg_10s".to_string()],
            note: "集成测试关闭",
            updated_by: None,
        },
    )
    .await
    .expect("关闭规则");
    assert_eq!(repo::risk::load_rules(&pool).await.unwrap().len(), 4);
}
