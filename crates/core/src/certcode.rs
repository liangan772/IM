//! 证书编号：`{PREFIX}-{YYMM}-{8 位 Base32}-{校验字符}`
//!
//! 例：`QA-2512-7K3M9XQ2-H`
//!
//! 校验位取 mod 36（0-9A-Z 共 36 个符号），比裸编号多挡住 35/36 的手抄错误；
//! 批量扫号时命中率降到 1/36，配合验真接口限流即可拦。
//! 不使用 '-' 作为校验符号，保证 `split('-')` 恒为 4 段。

const BASE32: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CHECKSUM: &[u8; 36] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";

pub fn kind_prefix(kind: &str) -> &'static str {
    match kind {
        "charter" => "CH",
        "office" => "OF",
        "qualification" => "QA",
        _ => "XX",
    }
}

/// 把序号编成定长 Base32（低位在前，不足补 0）。
pub fn encode_base32(mut value: u64, len: usize) -> String {
    let mut out = vec![b'0'; len];
    for slot in out.iter_mut() {
        *slot = BASE32[(value & 0b1_1111) as usize];
        value >>= 5;
    }
    String::from_utf8(out).expect("base32 alphabet is ascii")
}

/// 加权和 mod 36。权重视为「位置 +1」，让字符换位也能被发现。
pub fn checksum(payload: &str) -> char {
    let sum: u32 = payload
        .bytes()
        .enumerate()
        .map(|(i, b)| (b as u32) * (i as u32 + 1))
        .sum();
    CHECKSUM[(sum % 36) as usize] as char
}

/// 生成编号。`yymm` 形如 `2512`。
pub fn make_code(kind: &str, yymm: &str, seq: u64) -> String {
    let payload = format!("{}-{}-{}", kind_prefix(kind), yymm, encode_base32(seq, 8));
    let check = checksum(&payload);
    format!("{payload}-{check}")
}

/// 校验编号格式与校验位。
pub fn verify_code(code: &str) -> bool {
    let parts: Vec<&str> = code.split('-').collect();
    if parts.len() != 4 {
        return false;
    }
    if parts[0].len() != 2 || parts[1].len() != 4 || parts[2].len() != 8 || parts[3].len() != 1 {
        return false;
    }
    if !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if !parts[2].bytes().all(|b| BASE32.contains(&b)) {
        return false;
    }
    let payload = format!("{}-{}-{}", parts[0], parts[1], parts[2]);
    checksum(&payload) == parts[3].as_bytes()[0] as char
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_codes_are_valid() {
        for seq in [0u64, 1, 7, 42, 999, 123_456, u32::MAX as u64] {
            let code = make_code("qualification", "2512", seq);
            assert!(verify_code(&code), "{code} 应通过校验");
            assert_eq!(code.split('-').count(), 4);
        }
    }

    #[test]
    fn single_character_mutation_is_rejected() {
        let code = make_code("office", "2512", 42);
        let bytes = code.as_bytes();
        // 改动编号段任一位置，必须全部被拒
        for i in 3..bytes.len() {
            if bytes[i] == b'-' {
                continue;
            }
            let mut mutated = bytes.to_vec();
            mutated[i] = if bytes[i] == b'A' { b'B' } else { b'A' };
            let s = String::from_utf8(mutated).unwrap();
            assert!(!verify_code(&s), "篡改位置 {i} 后仍通过：{s}");
        }
    }

    #[test]
    fn malformed_codes_rejected() {
        for bad in [
            "",
            "QA-2512-7K3M9XQ2",
            "QA-2512-7K3M9XQ2-HH",
            "Q-2512-7K3M9XQ2-H",
            "QA-251X-7K3M9XQ2-H",
            "QA-2512-7K3M9XQ-H",
            "QA-2512-7K3M9XQ2-!",
        ] {
            assert!(!verify_code(bad), "应拒绝：{bad}");
        }
    }

    #[test]
    fn base32_is_order_stable_and_fixed_width() {
        assert_eq!(encode_base32(0, 8), "00000000");
        assert_eq!(encode_base32(1, 8), "10000000");
        assert_eq!(encode_base32(32, 8), "01000000");
        assert_eq!(encode_base32(31, 8).len(), 8);
    }

    #[test]
    fn checksum_is_deterministic() {
        assert_eq!(checksum("QA-2512-7K3M9XQ2"), checksum("QA-2512-7K3M9XQ2"));
        assert_ne!(checksum("QA-2512-7K3M9XQ2"), checksum("QA-2512-7K3M9XQ3"));
    }
}
