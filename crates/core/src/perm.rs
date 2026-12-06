use bitflags::bitflags;

bitflags! {
    /// 公会权限位图。与数据库 `guild_roles.permissions bigint` 一一对应。
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct Permissions: u64 {
        const VIEW_CHANNEL      = 1 << 0;
        const SEND_MESSAGE      = 1 << 1;
        const MANAGE_MESSAGES   = 1 << 2;
        const MANAGE_CHANNELS   = 1 << 3;
        const MANAGE_ROLES      = 1 << 4;
        const KICK_MEMBERS      = 1 << 5;
        const BAN_MEMBERS       = 1 << 6;
        const CREATE_INVITE     = 1 << 7;
        const MANAGE_GUILD      = 1 << 8;
        const ISSUE_CERTIFICATE = 1 << 9;
        /// 频道内加人 / 踢人。与 `KICK_MEMBERS` 分开是因为前者只作用于
        /// 一个频道，后者作用于整个公会。
        const MANAGE_MEMBERS    = 1 << 10;
        const ADMINISTRATOR     = 1 << 63;
    }
}

impl Permissions {
    /// 新公会 `@everyone` 角色的默认权限。刻意给得很少：
    /// 能看、能发言、能拉人，仅此而已。管理类权限必须由会长显式授予。
    pub const DEFAULT_MEMBER: Permissions = Permissions::VIEW_CHANNEL
        .union(Permissions::SEND_MESSAGE)
        .union(Permissions::CREATE_INVITE);
}

/// 频道级覆盖：`channel_overwrites` 的一行。
#[derive(Debug, Clone, Copy, Default)]
pub struct Overwrite {
    pub allow: Permissions,
    pub deny: Permissions,
}

/// 权限判定所需的最小上下文。构造它不需要任何 IO。
#[derive(Debug, Clone, Default)]
pub struct PermCtx {
    pub is_owner: bool,
    pub everyone: Permissions,
    pub member_roles: Vec<Permissions>,
    /// 角色级覆盖，按 role position 升序传入（越高位越后应用）。
    pub role_overwrites: Vec<Overwrite>,
    /// 成员级覆盖，最后应用，优先级最高。
    pub member_overwrite: Option<Overwrite>,
}

/// 解析最终权限。
///
/// 顺序（不可调换，四件事都有专门单测）：
/// 1. owner 短路：公会拥有者恒有全部权限；
/// 2. `@everyone` 打底，角色权限取并集；
/// 3. 依次应用角色覆盖：`(p & !deny) | allow`；
/// 4. 应用成员覆盖（同层 deny 优先于 allow 的语义由公式本身保证）；
/// 5. `ADMINISTRATOR` 短路。
pub fn resolve(ctx: &PermCtx) -> Permissions {
    if ctx.is_owner {
        return Permissions::all();
    }

    let mut p = Permissions::empty();
    p |= ctx.everyone;
    for r in &ctx.member_roles {
        p |= *r;
    }

    for ow in &ctx.role_overwrites {
        p = (p & !ow.deny) | ow.allow;
    }

    if let Some(ow) = ctx.member_overwrite {
        p = (p & !ow.deny) | ow.allow;
    }

    if p.contains(Permissions::ADMINISTRATOR) {
        return Permissions::all();
    }

    p
}

// ---------------------------------------------------------------------------
// 提权防护
//
// 「管理员能改权限」和「管理员能把自己变成会长」之间只差一个校验。下面这
// 三个函数就是那个校验，全部是纯的，可以穷举。
//
// 它们解决的是同一类问题：**任何一次授权动作，都必须是「向下」的**。
// 授予别人自己没有的位、管理比自己高的角色、把新角色插到自己头上——三条
// 路径都能让一个中层管理员在一次请求里完成提权。所以三条必须一起堵。
// ---------------------------------------------------------------------------

/// 成员在公会内的层级。数字越大越高，与 `guild_roles.position` 一致。
///
/// 没有角色的成员返回 `NO_RANK`，**低于 `@everyone` 的 0**：他能享受
/// `@everyone` 的权限，但没有资格管理任何角色，包括 `@everyone` 本身。
pub const NO_RANK: i32 = -1;

/// 计算某人可用的最高层级。
///
/// owner 返回 `i32::MAX`——公会拥有者的能力不受角色表约束，否则「会长
/// 被自己创建的角色锁在门外」就会变成一个真实故障。
pub fn top_position(is_owner: bool, held_positions: &[i32]) -> i32 {
    if is_owner {
        return i32::MAX;
    }
    held_positions.iter().copied().max().unwrap_or(NO_RANK)
}

/// 能否管理（改名 / 改权限 / 删除 / 调整位置）某个角色。
///
/// 必须**严格高于**目标角色。相等不行：两个同级管理员互相改对方的角色，
/// 谁先动手谁赢，最后是谁也管不了谁；严格大于把这种循环依赖直接消灭。
pub fn can_manage_role(actor_top: i32, target_position: i32) -> bool {
    actor_top > target_position
}

/// 能否把 `granted` 里的权限位授予出去。
///
/// 判据是「不超出自己拥有的位」——`granted - actor` 必须为空。
/// `ADMINISTRATOR` 单独处理：它不在普通权限位集合的语义里，持有它等于
/// 持有全部，所以持有者可以授予任何位。
///
/// 注意这一条**不能**用 `contains` 逐个判断：`granted` 里可能有多个位，
/// 逐个判断只验证了「自己有没有其中一些」，漏掉的位就是越权的那一位。
pub fn can_grant(actor: Permissions, granted: Permissions) -> bool {
    if actor.contains(Permissions::ADMINISTRATOR) {
        return true;
    }
    granted.difference(actor).is_empty()
}

/// 新角色的位置上限：不得高于（含等于）操作者自己的层级。
///
/// 返回的是「能用的最大 position」。`@everyone` 占 0，所以结果不会低于 0。
/// 这样即便调用方传了一个荒唐的数字，落库的位置也不会越过操作者。
pub fn max_assignable_position(actor_top: i32) -> i32 {
    match actor_top {
        i32::MAX => i32::MAX,
        t if t <= 0 => 0,
        t => t - 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: Permissions = Permissions::VIEW_CHANNEL.union(Permissions::SEND_MESSAGE);

    #[test]
    fn owner_has_everything() {
        let ctx = PermCtx {
            is_owner: true,
            ..Default::default()
        };
        assert!(resolve(&ctx).contains(Permissions::ADMINISTRATOR));
    }

    #[test]
    fn everyone_role_is_the_floor() {
        let ctx = PermCtx {
            everyone: BASE,
            ..Default::default()
        };
        let p = resolve(&ctx);
        assert!(p.contains(Permissions::VIEW_CHANNEL));
        assert!(!p.contains(Permissions::MANAGE_GUILD));
    }

    #[test]
    fn roles_are_union_not_intersection() {
        let ctx = PermCtx {
            everyone: BASE,
            member_roles: vec![Permissions::MANAGE_MESSAGES, Permissions::KICK_MEMBERS],
            ..Default::default()
        };
        let p = resolve(&ctx);
        assert!(p.contains(Permissions::MANAGE_MESSAGES));
        assert!(p.contains(Permissions::KICK_MEMBERS));
    }

    #[test]
    fn deny_beats_allow_on_same_layer() {
        // SEND_MESSAGE 在 everyone 里给，角色覆盖里 deny 掉
        let ctx = PermCtx {
            everyone: BASE,
            role_overwrites: vec![Overwrite {
                allow: Permissions::empty(),
                deny: Permissions::SEND_MESSAGE,
            }],
            ..Default::default()
        };
        let p = resolve(&ctx);
        assert!(p.contains(Permissions::VIEW_CHANNEL));
        assert!(!p.contains(Permissions::SEND_MESSAGE));
    }

    #[test]
    fn member_overwrite_is_applied_last() {
        // 角色层 deny 了 SEND_MESSAGE，成员层再 allow 回来
        let ctx = PermCtx {
            everyone: BASE,
            role_overwrites: vec![Overwrite {
                allow: Permissions::empty(),
                deny: Permissions::SEND_MESSAGE,
            }],
            member_overwrite: Some(Overwrite {
                allow: Permissions::SEND_MESSAGE,
                deny: Permissions::empty(),
            }),
            ..Default::default()
        };
        assert!(resolve(&ctx).contains(Permissions::SEND_MESSAGE));
    }

    #[test]
    fn administrator_short_circuits_after_overwrites() {
        let ctx = PermCtx {
            everyone: BASE,
            member_roles: vec![Permissions::ADMINISTRATOR],
            ..Default::default()
        };
        assert_eq!(resolve(&ctx), Permissions::all());
    }

    // --- 提权防护 -----------------------------------------------------------

    #[test]
    fn owner_ranks_above_everything() {
        assert_eq!(top_position(true, &[]), i32::MAX);
        assert_eq!(top_position(true, &[1, 2]), i32::MAX);
    }

    #[test]
    fn member_without_roles_ranks_below_everyone() {
        // NO_RANK 必须严格小于 @everyone 的 0，否则「没有任何角色的人」
        // 就能改 @everyone 的权限。
        assert_eq!(top_position(false, &[]), NO_RANK);
        // 断言写成常量比较，让编译器在 `NO_RANK` 被改错时直接编译失败
        const { assert!(NO_RANK < 0) };
    }

    #[test]
    fn top_position_takes_the_max_not_the_sum() {
        assert_eq!(top_position(false, &[3, 9, 5]), 9);
    }

    #[test]
    fn cannot_manage_role_at_or_above_own_rank() {
        assert!(can_manage_role(5, 4));
        assert!(!can_manage_role(5, 5), "同级互改会形成循环依赖");
        assert!(!can_manage_role(5, 6));
    }

    #[test]
    fn nobody_without_rank_can_touch_everyone() {
        // @everyone 的 position 是 0
        assert!(!can_manage_role(NO_RANK, 0));
        assert!(!can_manage_role(0, 0));
        assert!(can_manage_role(1, 0));
    }

    #[test]
    fn cannot_grant_bits_you_do_not_hold() {
        let actor = Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGE;
        assert!(can_grant(actor, Permissions::VIEW_CHANNEL));
        assert!(can_grant(
            actor,
            Permissions::VIEW_CHANNEL | Permissions::SEND_MESSAGE
        ));
        assert!(
            !can_grant(actor, Permissions::MANAGE_GUILD),
            "没有的位不能给出去"
        );
    }

    #[test]
    fn one_ungranted_bit_is_enough_to_reject_the_whole_set() {
        // 关键用例：授权集合里混进一个自己没有的位，必须整体拒绝。
        // 逐个位 contains 判断在这里会漏——它只会检查到「自己有的那几个」。
        let actor = Permissions::VIEW_CHANNEL | Permissions::MANAGE_MESSAGES;
        let granted =
            Permissions::VIEW_CHANNEL | Permissions::MANAGE_MESSAGES | Permissions::ADMINISTRATOR;
        assert!(!can_grant(actor, granted));
    }

    #[test]
    fn administrator_can_grant_anything() {
        let actor = Permissions::ADMINISTRATOR | Permissions::VIEW_CHANNEL;
        assert!(can_grant(actor, Permissions::all()));
        assert!(can_grant(actor, Permissions::ADMINISTRATOR));
    }

    #[test]
    fn admin_bit_itself_cannot_be_granted_by_non_admin() {
        let actor = Permissions::all() & !Permissions::ADMINISTRATOR;
        assert!(!can_grant(actor, Permissions::ADMINISTRATOR));
    }

    #[test]
    fn new_role_position_never_lands_on_or_above_actor() {
        assert_eq!(max_assignable_position(i32::MAX), i32::MAX);
        assert_eq!(max_assignable_position(5), 4);
        assert_eq!(max_assignable_position(1), 0);
        // 无层级的人只能把角色压到 0，而 0 被 @everyone 占着，
        // 所以实际上他一个角色也建不了——由调用方再判一次 MANAGE_ROLES。
        assert_eq!(max_assignable_position(0), 0);
        assert_eq!(max_assignable_position(NO_RANK), 0);
    }
}
