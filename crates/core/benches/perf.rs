//! 纯函数性能基准。
//!
//! # 为什么只测这几个东西
//!
//! 这里测的全部是**每条请求都会跑、且不碰 IO** 的代码。它们决定了单核的
//! 天花板：如果权限解析要 50µs，那 4 核机器光鉴权就只能跑 8 万 QPS，再多
//! 的数据库连接也救不回来。
//!
//! HTTP 端的端到端压测（QPS / P99 / 连接数）不在这里——那需要真库、真
//! Redis 和一台干净机器，见 `docs/concurrency.md` 的场景表与
//! `scripts/load.sh`。混在一起的结果是「测了个寂寞」：既没有微基准的
//! 稳定性，也没有压测的真实性。
//!
//! 运行：
//! ```bash
//! cargo bench -p im-core
//! cargo bench -p im-core -- perm        # 只跑权限
//! ```

use criterion::{black_box, criterion_group, criterion_main, BatchSize, Criterion};

use im_core::perm::{self, Overwrite, PermCtx, Permissions};
use im_core::risk::{Consequence, Expr, Facts, Rule, RuleSet, Thresholds, Value};

// ---------------------------------------------------------------------------
// 权限解析
// ---------------------------------------------------------------------------

/// 一个「中等复杂度」的公会成员：`@everyone` 打底 + 3 个角色 + 2 层角色覆盖
/// + 1 层成员覆盖。
///
/// 这个形状取自真实场景里最贵的一档：管理员给自己叠了几个角色，又在频道上
/// 做了例外。纯 `@everyone` 的成员比这便宜一半，但压测要按最坏情况算。
fn perm_ctx() -> PermCtx {
    PermCtx {
        is_owner: false,
        everyone: Permissions::VIEW_CHANNEL
            | Permissions::SEND_MESSAGE
            | Permissions::CREATE_INVITE,
        member_roles: vec![
            Permissions::MANAGE_MESSAGES,
            Permissions::KICK_MEMBERS,
            Permissions::VIEW_CHANNEL,
        ],
        role_overwrites: vec![
            Overwrite {
                allow: Permissions::VIEW_CHANNEL,
                deny: Permissions::empty(),
            },
            Overwrite {
                allow: Permissions::empty(),
                deny: Permissions::SEND_MESSAGE,
            },
        ],
        member_overwrite: Some(Overwrite {
            allow: Permissions::SEND_MESSAGE,
            deny: Permissions::empty(),
        }),
    }
}

fn bench_perm(c: &mut Criterion) {
    let ctx = perm_ctx();
    c.bench_function("perm::resolve (5 layers)", |b| {
        b.iter(|| perm::resolve(black_box(&ctx)));
    });

    // 提权防护的三个判断。它们在任何一次「改角色 / 设覆盖」请求上都会跑，
    // 便宜到几乎测不出来才是对的——所以这里用 throughput 模式，让数字
    // 落在「每秒几千万次」的量级上，一眼就能看出它不可能是瓶颈。
    let actor =
        Permissions::VIEW_CHANNEL | Permissions::MANAGE_MESSAGES | Permissions::SEND_MESSAGE;
    let granted = Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGE;
    c.bench_function("perm::can_grant", |b| {
        b.iter(|| perm::can_grant(black_box(actor), black_box(granted)));
    });
    c.bench_function("perm::can_manage_role", |b| {
        b.iter(|| perm::can_manage_role(black_box(5), black_box(3)));
    });
}

// ---------------------------------------------------------------------------
// 风控求值
// ---------------------------------------------------------------------------

const SEED: &str = include_str!("../../../migrations/0003_seed_risk.sql");

/// 从迁移里抠 `'{...}'::jsonb` 字面量。
///
/// 直接读迁移而不是在基准里抄一份规则：抄一份之后，基准测的就是一份
/// 与实际线上不同的规则集，数字再好看也没有意义。
fn jsonb_literals(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\'' && bytes[i + 1] == b'{' {
            let start = i + 1;
            if let Some(rel) = sql[start..].find("}'::jsonb") {
                out.push(sql[start..start + rel + 1].to_string());
                i = start + rel + 6;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// 真实种子规则集（5 条），全部挂在 `message.create` 上。
fn seed_ruleset() -> RuleSet {
    let rules: Vec<Rule> = jsonb_literals(SEED)
        .into_iter()
        .filter(|raw| raw.contains("\"op\""))
        .enumerate()
        .map(|(i, raw)| {
            let when: Expr = serde_json::from_str(&raw).expect("种子规则应可解析");
            Rule {
                id: format!("seed.{i}"),
                // 用 `*` 让所有规则都参与求值：基准要的是最坏情况，
                // 而不是「scope 不匹配所以一条都不跑」。
                scope: "*".into(),
                priority: i as u32 * 10,
                when,
                then: Consequence {
                    score: 30,
                    reason: "BENCH".into(),
                },
                requires: Vec::new(),
                stop: false,
                hard_deny: false,
                canary_pct: 0,
                note: String::new(),
            }
        })
        .collect();

    RuleSet::build("bench", &rules, Thresholds::default()).expect("种子规则集应可构建")
}

/// 一个「正常活跃用户」的事实集：速率不高、内容不长、帐号不新。
/// 这种请求会跑完所有规则而一条都不命中——这正是最常见的路径。
fn facts() -> Facts {
    let mut f = Facts::new("message.create");
    f.set("rate.msg_10s", Value::Int(3));
    f.set("rate.msg_1m", Value::Int(12));
    f.set("content.len", Value::Int(42));
    f.set("content.link_count", Value::Int(0));
    f.set("user.account_age_hours", Value::Int(720));
    f.set("guild.age_days", Value::Int(90));
    f.set("guild.member_count", Value::Int(1200));
    f.set("rep.score", Value::Int(10));
    f
}

fn bench_risk(c: &mut Criterion) {
    let rs = seed_ruleset();
    let f = facts();

    let mut g = c.benchmark_group("risk");
    g.bench_function("evaluate_for (5 rules, no hit)", |b| {
        b.iter(|| rs.evaluate_for(black_box(&f), black_box("user-1")));
    });

    // 带灰度规则的路径要多算一次哈希。这里用同一份规则但给一个假主体，
    // 衡量的是「每个请求都要多做的那一次 hash」。
    g.bench_function("evaluate_for (subject hash)", |b| {
        b.iter(|| rs.evaluate_for(black_box(&f), black_box("018f-very-long-user-id")));
    });
    g.finish();
}

fn bench_facts(c: &mut Criterion) {
    // 构造 Facts 本身也在热路径上：每条消息都要建一个。
    c.bench_function("Facts::new + 8 sets", |b| {
        b.iter(|| {
            let mut f = Facts::new(black_box("message.create"));
            f.set("rate.msg_10s", Value::Int(3));
            f.set("rate.msg_1m", Value::Int(12));
            f.set("content.len", Value::Int(42));
            f.set("content.link_count", Value::Int(0));
            f.set("user.account_age_hours", Value::Int(720));
            f.set("guild.age_days", Value::Int(90));
            f.set("guild.member_count", Value::Int(1200));
            f.set("rep.score", Value::Int(10));
            black_box(&f);
        });
    });
}

// ---------------------------------------------------------------------------
// 预签名
// ---------------------------------------------------------------------------

fn bench_presign(c: &mut Criterion) {
    let now = chrono::Utc::now();
    c.bench_function("sigv4::presign", |b| {
        b.iter_batched(
            || now,
            |now| {
                im_shared::sigv4::presign(black_box(&im_shared::sigv4::Presign {
                    method: "PUT",
                    host: "s3.example.com",
                    path: "/bucket/im/avatar/018f0a3c-1111-7000-8000-000000000000/abc.png",
                    region: "us-east-1",
                    access_key: "AKIAIOSFODNN7EXAMPLE",
                    secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                    expires_secs: 300,
                    now,
                }))
            },
            BatchSize::SmallInput,
        );
    });
}

// ---------------------------------------------------------------------------
// 客户端 IP
// ---------------------------------------------------------------------------

fn bench_client_ip(c: &mut Criterion) {
    use std::net::IpAddr;
    let trusted: Vec<im_shared::net::Cidr> = ["10.0.0.0/8", "192.168.0.0/16"]
        .iter()
        .map(|s| im_shared::net::Cidr::parse(s).unwrap())
        .collect();
    let peer: IpAddr = "10.0.0.5".parse().unwrap();
    let xff = "1.1.1.1, 203.0.113.9, 192.168.1.1";

    c.bench_function("net::client_ip (trusted proxy, 3 hops)", |b| {
        b.iter(|| im_shared::net::client_ip(black_box(Some(peer)), black_box(Some(xff)), &trusted));
    });

    c.bench_function("net::client_ip (untrusted peer, ignores xff)", |b| {
        let p: IpAddr = "203.0.113.9".parse().unwrap();
        b.iter(|| im_shared::net::client_ip(black_box(Some(p)), black_box(Some(xff)), &trusted));
    });
}

criterion_group!(
    benches,
    bench_perm,
    bench_risk,
    bench_facts,
    bench_presign,
    bench_client_ip
);
criterion_main!(benches);
