use chrono::{DateTime, Utc};

/// 证书类型。与 `certificates.kind` 取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertKind {
    /// 章程 / 公约签署证书
    Charter,
    /// 职务证书（负责人、管理）
    Office,
    /// 公会资质证书
    Qualification,
}

impl CertKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CertKind::Charter => "charter",
            CertKind::Office => "office",
            CertKind::Qualification => "qualification",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "charter" => Some(CertKind::Charter),
            "office" => Some(CertKind::Office),
            "qualification" => Some(CertKind::Qualification),
            _ => None,
        }
    }
}

/// 平台级资格闸门。与「公会内权限」是两件事：
/// 权限回答「你在本公会能不能做」，gate 回答「你有没有资格做」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    DeclareMatch,
    LockRoster,
    ManageChannel,
    CreateTeam,
    SubmitResult,
}

impl Gate {
    /// 每个闸门要求的证书类型（需全部满足）。
    pub fn required(self) -> &'static [CertKind] {
        match self {
            Gate::DeclareMatch => &[CertKind::Office],
            Gate::LockRoster => &[CertKind::Office],
            Gate::ManageChannel => &[CertKind::Office],
            Gate::SubmitResult => &[CertKind::Office],
            Gate::CreateTeam => &[CertKind::Qualification, CertKind::Charter],
        }
    }
}

/// 证书投影的一行（来自 `cert_projection` 物化表）。
#[derive(Debug, Clone)]
pub struct CertState {
    pub kind: CertKind,
    pub active: bool,
    pub valid_until: Option<DateTime<Utc>>,
}

/// 有效 = 状态为 issued 且未过期。
///
/// 边界约定：`now == valid_until` 视为**已过期**。取严格大于，
/// 避免「到期当天最后一毫秒还能用」这种说不清的口径。
pub fn is_active(state: &CertState, now: DateTime<Utc>) -> bool {
    if !state.active {
        return false;
    }
    match state.valid_until {
        Some(t) => now < t,
        None => true,
    }
}

/// 闸门判定：所需证书类型全部有效才放行。
pub fn can(certs: &[CertState], gate: Gate, now: DateTime<Utc>) -> bool {
    gate.required()
        .iter()
        .all(|need| certs.iter().any(|c| c.kind == *need && is_active(c, now)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, 0, 0, 0).unwrap()
    }

    fn office(until: Option<DateTime<Utc>>) -> CertState {
        CertState {
            kind: CertKind::Office,
            active: true,
            valid_until: until,
        }
    }

    #[test]
    fn office_cert_satisfies_manage_channel() {
        let certs = vec![office(Some(at(2027, 1, 1)))];
        assert!(can(&certs, Gate::ManageChannel, at(2026, 12, 6)));
    }

    #[test]
    fn expired_cert_does_not_satisfy() {
        let certs = vec![office(Some(at(2026, 1, 1)))];
        assert!(!can(&certs, Gate::ManageChannel, at(2026, 12, 6)));
    }

    #[test]
    fn exact_expiry_instant_counts_as_expired() {
        let until = at(2026, 12, 6);
        let certs = vec![office(Some(until))];
        assert!(!is_active(&certs[0], until));
        assert!(!can(&certs, Gate::ManageChannel, until));
    }

    #[test]
    fn revoked_projection_flag_wins() {
        let mut c = office(Some(at(2030, 1, 1)));
        c.active = false;
        assert!(!can(&[c], Gate::ManageChannel, at(2026, 12, 6)));
    }

    #[test]
    fn create_team_needs_both_certificates() {
        let only_office = vec![office(Some(at(2030, 1, 1)))];
        assert!(!can(&only_office, Gate::CreateTeam, at(2026, 12, 6)));

        let both = vec![
            office(Some(at(2030, 1, 1))),
            CertState {
                kind: CertKind::Qualification,
                active: true,
                valid_until: Some(at(2030, 1, 1)),
            },
            CertState {
                kind: CertKind::Charter,
                active: true,
                valid_until: None,
            },
        ];
        assert!(can(&both, Gate::CreateTeam, at(2026, 12, 6)));
    }

    #[test]
    fn permanent_certificate_never_expires() {
        let certs = vec![office(None)];
        assert!(can(&certs, Gate::ManageChannel, at(2099, 1, 1)));
    }
}
