//! 客户端 IP 判定与 CIDR 匹配。
//!
//! # 这个模块存在的唯一理由
//!
//! 「按 IP 限流」如果直接用 `X-Forwarded-For` 里最左边的地址，等于没限流——
//! 那个头是客户端自己写的，随便填。所以必须先回答一个问题：**这个 HTTP
//! 请求是不是真的由我们的反向代理转发的？**
//!
//! 判据只有一个：TCP 对端地址（`peer`）是否在**可信代理**名单里。
//! - 对端不可信 → 直接用对端地址，**完全忽略** `X-Forwarded-For`；
//! - 对端可信 → 从 `X-Forwarded-For` 的**右端**往左扫，跳过可信代理，
//!   第一个不可信的就是真实客户端。
//!
//! 从右往左是关键。攻击者控制的是左端（他可以在自己的头里塞任意内容），
//! 但无法改写右侧由各级代理追加的部分。从左往右取第一个，拿到的一定是
//! 伪造值。
//!
//! # 为什么要把 IPv4-mapped IPv6 归一化
//!
//! Linux 双栈 socket 上，一个 IPv4 客户端的对端地址是 `::ffff:1.2.3.4`。
//! 如果配置里写的是 `10.0.0.0/8`（一个 v4 CIDR），不做归一化就永远匹配不上，
//! 于是「可信代理」名单静默失效、所有请求都按不可信处理——IP 限流全部
//! 退化成「按代理 IP 限流」，等于把所有用户算成一个人。

use std::net::IpAddr;

/// 一个 CIDR 网段。
///
/// 不用第三方 `ipnet` crate：我们只需要「解析 + 判断包含」两件事，
/// 二十行手写代码换来一个可以穷举的测试面，比引入依赖划算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    base: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// 解析 `1.2.3.4/24`、`::1/128` 或裸地址（按 /32、/128 处理）。
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let (addr_part, prefix_part) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (s, None),
        };

        let addr: IpAddr = addr_part.trim().parse().ok()?;
        let addr = normalize(addr);
        let max = match addr {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };

        let prefix = match prefix_part {
            None => max,
            Some(p) => {
                let n: u8 = p.trim().parse().ok()?;
                // 前缀长度超界是配置错误，直接拒掉而不是截断：
                // `/33` 被悄悄当成 `/32`，运维会以为自己配的是更大的网段。
                if n > max {
                    return None;
                }
                n
            }
        };

        Some(Cidr { base: addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = normalize(ip);
        // 版本不同一律不匹配：`10.0.0.0/8` 不能匹配任何 IPv6 地址，
        // 否则 `::ffff:10.0.0.1` 归一化之后两条路都能进来。
        match (self.base, ip) {
            (IpAddr::V4(base), IpAddr::V4(ip)) => {
                let mask = v4_mask(self.prefix);
                u32::from(base) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(base), IpAddr::V6(ip)) => {
                let mask = v6_mask(self.prefix);
                u128::from(base) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

fn v4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32))
    }
}

fn v6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix.min(128))
    }
}

/// 把 `::ffff:a.b.c.d` 折回 IPv4。
pub fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

/// 判定客户端真实 IP。
///
/// - `peer`：TCP 对端地址。拿不到（比如单元测试、unix socket）时为 `None`；
/// - `xff`：`X-Forwarded-For` 头的原始值；
/// - `trusted`：可信代理网段。
///
/// 返回 `None` 表示**无法判定**。调用方对 `None` 的正确处理是「跳过 IP 维度
/// 限流」，而不是「当成某个默认值」——猜测一个 IP 会让限流器把不相关的人
/// 串在一起。
pub fn client_ip(peer: Option<IpAddr>, xff: Option<&str>, trusted: &[Cidr]) -> Option<IpAddr> {
    let peer = normalize(peer?);

    // 对端不是我们的代理：它说什么都不算数。
    if !trusted.iter().any(|c| c.contains(peer)) {
        return Some(peer);
    }

    let Some(raw) = xff else {
        // 可信代理没带 XFF：说明这个请求不是经它转发的，或者它被配置成
        // 不追加头。两种情况都只能退回对端地址。
        return Some(peer);
    };

    let hops: Vec<&str> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if hops.is_empty() {
        return Some(peer);
    }

    // 从右往左：右侧是最近一跳代理追加的，可信度最高。
    for hop in hops.iter().rev() {
        // 有一项解析不了就整体放弃判定。不猜、不跳过——「跳过这一项继续找」
        // 会让攻击者在头里插一段垃圾就绕过整条链。
        let Ok(ip) = hop.parse::<IpAddr>() else {
            return None;
        };
        let ip = normalize(ip);
        if trusted.iter().any(|c| c.contains(ip)) {
            continue;
        }
        return Some(ip);
    }

    // 全链路都是可信代理：取最左那个（它是最初发起方）。
    hops.first()
        .and_then(|h| h.parse::<IpAddr>().ok())
        .map(normalize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn cidrs(list: &[&str]) -> Vec<Cidr> {
        list.iter().map(|s| Cidr::parse(s).unwrap()).collect()
    }

    #[test]
    fn parses_v4_and_v6_with_and_without_prefix() {
        assert!(Cidr::parse("10.0.0.0/8").is_some());
        assert!(Cidr::parse("10.0.0.1").is_some());
        assert!(Cidr::parse("::1/128").is_some());
        assert!(Cidr::parse("").is_none());
        assert!(Cidr::parse("not-an-ip").is_none());
        // 前缀超界必须拒绝，不能截断
        assert!(Cidr::parse("10.0.0.0/33").is_none());
        assert!(Cidr::parse("::1/129").is_none());
    }

    #[test]
    fn prefix_rejects_out_of_range_instead_of_truncating() {
        // 如果 `/33` 被当成 `/32`，运维会以为整个 /8 都被信任
        assert_eq!(Cidr::parse("10.0.0.0/33"), None);
    }

    #[test]
    fn v4_contains_respects_prefix_length() {
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains(ip("10.1.2.3")));
        assert!(c.contains(ip("10.255.255.255")));
        assert!(!c.contains(ip("11.0.0.1")));
        assert!(!c.contains(ip("9.255.255.255")));
    }

    #[test]
    fn slash32_matches_exactly_one_address() {
        let c = Cidr::parse("192.168.1.7/32").unwrap();
        assert!(c.contains(ip("192.168.1.7")));
        assert!(!c.contains(ip("192.168.1.8")));
    }

    #[test]
    fn slash0_matches_everything_of_the_same_family() {
        let c = Cidr::parse("0.0.0.0/0").unwrap();
        assert!(c.contains(ip("1.2.3.4")));
        assert!(c.contains(ip("255.255.255.255")));
        // 不同协议族不匹配
        assert!(!c.contains(ip("::1")));
    }

    #[test]
    fn families_never_cross_match() {
        let v4 = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(!v4.contains(ip("::1")));
        let v6 = Cidr::parse("fe80::/10").unwrap();
        assert!(!v6.contains(ip("10.0.0.1")));
    }

    #[test]
    fn ipv4_mapped_v6_is_normalized() {
        // Linux 双栈 socket 上 IPv4 客户端就是这个形状
        let c = Cidr::parse("10.0.0.0/8").unwrap();
        assert!(c.contains(ip("::ffff:10.1.2.3")));
        assert_eq!(normalize(ip("::ffff:10.1.2.3")), ip("10.1.2.3"));
    }

    #[test]
    fn untrusted_peer_ignores_forwarded_header_entirely() {
        // 这是整个模块最重要的一条：客户端自己发的 XFF 必须被无视，
        // 否则「按 IP 限流」就是一句空话。
        let trusted = cidrs(&["10.0.0.0/8"]);
        let got = client_ip(Some(ip("203.0.113.9")), Some("1.1.1.1"), &trusted);
        assert_eq!(got, Some(ip("203.0.113.9")));
    }

    #[test]
    fn trusted_peer_uses_rightmost_untrusted_hop() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        // 客户端伪造了 `1.1.1.1`，真实链路是 client → 代理(10.0.0.5)
        let got = client_ip(Some(ip("10.0.0.5")), Some("1.1.1.1, 203.0.113.9"), &trusted);
        assert_eq!(got, Some(ip("203.0.113.9")), "必须取右侧真实那一跳");
    }

    #[test]
    fn multiple_trusted_proxies_are_skipped() {
        let trusted = cidrs(&["10.0.0.0/8", "192.168.0.0/16"]);
        let got = client_ip(
            Some(ip("10.0.0.5")),
            Some("1.1.1.1, 203.0.113.9, 192.168.1.1"),
            &trusted,
        );
        assert_eq!(got, Some(ip("203.0.113.9")));
    }

    #[test]
    fn all_hops_trusted_falls_back_to_leftmost() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        let got = client_ip(Some(ip("10.0.0.9")), Some("10.0.0.1, 10.0.0.2"), &trusted);
        assert_eq!(got, Some(ip("10.0.0.1")));
    }

    #[test]
    fn malformed_hop_aborts_instead_of_guessing() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        // 最右一跳（本该是客户端）解析不了：不能猜，也不该往左退一级——
        // 往左退拿到的正是攻击者可控的那一段。
        let got = client_ip(Some(ip("10.0.0.5")), Some("garbage"), &trusted);
        assert_eq!(got, None);

        // 右侧全是可信代理，必须继续往左扫时撞到垃圾：同样放弃。
        let got = client_ip(Some(ip("10.0.0.5")), Some("garbage, 10.0.0.7"), &trusted);
        assert_eq!(got, None);
    }

    #[test]
    fn unreachable_left_side_garbage_does_not_matter() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        // 从右往左第一跳就是真实客户端，左侧的垃圾根本不会被读到。
        // 这不是漏洞：那一段本来就在攻击者可控范围内，我们从不采信它。
        let got = client_ip(Some(ip("10.0.0.5")), Some("garbage, 203.0.113.9"), &trusted);
        assert_eq!(got, Some(ip("203.0.113.9")));
    }

    #[test]
    fn missing_peer_yields_none() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        assert_eq!(client_ip(None, Some("1.2.3.4"), &trusted), None);
    }

    #[test]
    fn trusted_peer_without_xff_uses_peer() {
        let trusted = cidrs(&["10.0.0.0/8"]);
        assert_eq!(
            client_ip(Some(ip("10.0.0.5")), None, &trusted),
            Some(ip("10.0.0.5"))
        );
        assert_eq!(
            client_ip(Some(ip("10.0.0.5")), Some("  ,  "), &trusted),
            Some(ip("10.0.0.5"))
        );
    }

    #[test]
    fn empty_trust_list_means_no_proxy_is_trusted() {
        let got = client_ip(Some(ip("10.0.0.5")), Some("203.0.113.9"), &[]);
        assert_eq!(got, Some(ip("10.0.0.5")), "没配可信代理时，头一律不可信");
    }

    #[test]
    fn v4_peer_reported_as_v6_still_matches_trusted_proxy() {
        // 真实的坑：双栈监听下 peer 是 ::ffff:10.0.0.5，配置写的是 10.0.0.0/8
        let trusted = cidrs(&["10.0.0.0/8"]);
        let got = client_ip(Some(ip("::ffff:10.0.0.5")), Some("203.0.113.9"), &trusted);
        assert_eq!(got, Some(ip("203.0.113.9")));
    }

    #[test]
    fn v4_mask_boundary() {
        assert_eq!(v4_mask(0), 0);
        assert_eq!(v4_mask(32), u32::MAX);
        assert_eq!(v4_mask(8), u32::from(Ipv4Addr::new(255, 0, 0, 0)));
        assert_eq!(v4_mask(24), u32::from(Ipv4Addr::new(255, 255, 255, 0)));
    }
}
