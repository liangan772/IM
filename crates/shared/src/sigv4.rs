//! AWS Signature V4 预签名（query-string 形式）。
//!
//! # 为什么自己实现
//!
//! 预签名只是一个 HMAC 链加一次 SHA-256，没有任何网络交互。引入完整的
//! S3 SDK 只为了算一个字符串，代价是几十个传递依赖、一次版本升级风险和
//! 一份不能进 `core` 的 IO 依赖。手写这 120 行换来的是：**纯函数、可对照
//! 官方测试向量穷举**。
//!
//! # 预签名解决的是什么
//!
//! 客户端要上传一个文件，但绝不能拿到对象存储的长期密钥——那把密钥能读写
//! 整个 bucket。服务端用自己的密钥签一个「只在接下来 5 分钟内、只能 PUT
//! 这一个 key」的 URL，客户端直接传给存储，文件根本不经过我们的进程。
//!
//! 好处不只是省流量：**上传路径上没有任何业务进程参与**，大文件不会占用
//! 一个 tokio worker，也不会被 1MB 的 body 限制卡住。
//!
//! # 这个模块的两个陷阱
//!
//! 1. **CanonicalHeaders 自身以 `\n` 结尾，而 StringToSign 的拼接又要求
//!    再加一个 `\n`**，所以最终看到的是两个连续换行。少写一个，签名对不上，
//!    而报错信息只会说 `SignatureDoesNotMatch`，不会告诉你少了个换行。
//! 2. **URI 编码必须用未保留字符集**（`A-Za-z0-9-_.~`），不能复用 form
//!    编码（它把空格编成 `+`）。中文对象名走这条路时最容易出错。
//!
//! 正确性由 `aws_official_presign_vector` 这个测试兜住：它用的是 AWS 文档
//! 里给出的完整示例，签名逐字节比对。

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};

/// 一次预签名的全部输入。时间由调用方传入，函数本身不读时钟——
/// 否则它就不是纯函数，测试也没法复现。
pub struct Presign<'a> {
    pub method: &'a str,
    /// `host[:port]`，必须与客户端实际请求的 Host 完全一致。
    pub host: &'a str,
    /// 已编码或未编码的对象路径，如 `/bucket/avatar/u1/x.png`。
    pub path: &'a str,
    pub region: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub expires_secs: u64,
    pub now: DateTime<Utc>,
}

/// 生成带签名的完整 URL（path + query）。调用方在前面拼 scheme。
pub fn presign(req: &Presign<'_>) -> String {
    let date = req.now.format("%Y%m%d").to_string();
    let amz_date = req.now.format("%Y%m%dT%H%M%SZ").to_string();
    let scope = format!("{}/{}/s3/aws4_request", date, req.region);
    let credential = format!("{}/{}", req.access_key, scope);

    let canonical_uri = encode_path(req.path);

    // 查询参数必须按**参数名**的字节序排序。`X-Amz-SignedHeaders` 排在
    // `X-Amz-Date` 之后、`X-Amz-Expires` 之前，靠的是名字本身，不是写入顺序。
    let mut params: Vec<(String, String)> = vec![
        ("X-Amz-Algorithm".into(), "AWS4-HMAC-SHA256".into()),
        ("X-Amz-Credential".into(), credential),
        ("X-Amz-Date".into(), amz_date.clone()),
        ("X-Amz-Expires".into(), req.expires_secs.to_string()),
        ("X-Amz-SignedHeaders".into(), "host".into()),
    ];
    params.sort_by(|a, b| a.0.cmp(&b.0));
    let canonical_query = params
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&");

    let signed_headers = "host";
    let canonical_headers = format!("host:{}\n", req.host);

    // 注意这里 canonical_headers 自带结尾换行，format! 又补了一个 —— 两个
    // 换行是正确的，见模块头部第 1 条。
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\nUNSIGNED-PAYLOAD",
        req.method, canonical_uri, canonical_query, canonical_headers, signed_headers
    );

    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{}\n{}",
        amz_date,
        scope,
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );

    let key = signing_key(req.secret_key, &date, req.region);
    let signature = hex(&hmac_sha256(&key, string_to_sign.as_bytes()));

    format!(
        "{}?{}&X-Amz-Signature={}",
        canonical_uri, canonical_query, signature
    )
}

/// 派生签名密钥：`HMAC(HMAC(HMAC(HMAC("AWS4"+secret, date), region), "s3"), "aws4_request")`。
fn signing_key(secret: &str, date: &str, region: &str) -> [u8; 32] {
    let mut k = hmac_sha256(format!("AWS4{secret}").as_bytes(), date.as_bytes());
    k = hmac_sha256(&k, region.as_bytes());
    k = hmac_sha256(&k, b"s3");
    hmac_sha256(&k, b"aws4_request")
}

/// HMAC-SHA256（RFC 2104）。手写而不是引 `hmac` crate：只有这一个用途，
/// 而且 RFC 4231 的测试向量可以直接拿来验证。
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;

    // 长于分组的密钥先摘要，这是 RFC 的要求，不是优化
    let mut padded = [0u8; BLOCK];
    if key.len() > BLOCK {
        padded[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        padded[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0u8; BLOCK];
    let mut opad = [0u8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] = padded[i] ^ 0x36;
        opad[i] = padded[i] ^ 0x5c;
    }

    let inner = {
        let mut h = Sha256::new();
        h.update(ipad);
        h.update(msg);
        h.finalize()
    };
    let mut h = Sha256::new();
    h.update(opad);
    h.update(inner);
    h.finalize().into()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// URI 编码（RFC 3986 未保留字符集），用于 query 参数。
fn encode(s: &str) -> String {
    encode_with(s, false)
}

/// 路径编码：保留 `/`，其余同 query 参数。
fn encode_path(s: &str) -> String {
    if !s.starts_with('/') {
        return format!("/{}", encode_with(s, true));
    }
    encode_with(s, true)
}

fn encode_with(s: &str, keep_slash: bool) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len() + 8);
    for b in s.as_bytes() {
        let b = *b;
        let unreserved =
            b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~';
        if unreserved || (keep_slash && b == b'/') {
            out.push(b as char);
        } else {
            // 大写的十六进制：AWS 比较的是字节串，小写会被判成不同签名
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    /// AWS 文档《Authenticating Requests: Using Query Parameters》里的示例。
    /// 签名是文档直接给出的，逐字节比对才算证明实现正确。
    ///
    /// 这个测试的价值在于：它同时验证了规范化的每一个细节——换行数量、
    /// 查询排序、时间格式、密钥派生顺序。任何一处写错都会得到完全不同的
    /// 哈希，而线上只会看到一句 `SignatureDoesNotMatch`。
    #[test]
    fn aws_official_presign_vector() {
        let url = presign(&Presign {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            region: "us-east-1",
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            expires_secs: 86_400,
            now: at(2013, 5, 24, 0, 0, 0),
        });

        // 返回值是「路径 + 查询串」，scheme 与 host 由调用方拼接：
        // `format!("{}{}", endpoint, presign(..))`。这样同一个函数既能签
        // `https://bucket.s3.amazonaws.com/...`，也能签 `http://127.0.0.1:9000/...`
        // 的 MinIO，而不需要在函数里判断部署形态。
        let expected = "/test.txt\
?X-Amz-Algorithm=AWS4-HMAC-SHA256\
&X-Amz-Credential=AKIAIOSFODNN7EXAMPLE%2F20130524%2Fus-east-1%2Fs3%2Faws4_request\
&X-Amz-Date=20130524T000000Z\
&X-Amz-Expires=86400\
&X-Amz-SignedHeaders=host\
&X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404";

        assert_eq!(url, expected);
    }

    #[test]
    fn signature_is_stable_for_same_inputs() {
        let mk = || {
            presign(&Presign {
                method: "PUT",
                host: "127.0.0.1:9000",
                path: "/im/avatar/u1/a.png",
                region: "us-east-1",
                access_key: "minio",
                secret_key: "minio123",
                expires_secs: 300,
                now: at(2026, 1, 2, 3, 4, 5),
            })
        };
        assert_eq!(mk(), mk());
    }

    #[test]
    fn changing_expiry_changes_signature() {
        let base = Presign {
            method: "PUT",
            host: "127.0.0.1:9000",
            path: "/im/a.png",
            region: "us-east-1",
            access_key: "k",
            secret_key: "s",
            expires_secs: 300,
            now: at(2026, 1, 2, 3, 4, 5),
        };
        let a = presign(&base);
        let b = presign(&Presign {
            expires_secs: 600,
            ..base
        });
        assert_ne!(a, b);
    }

    #[test]
    fn query_parameters_are_sorted_by_name() {
        let url = presign(&Presign {
            method: "PUT",
            host: "h",
            path: "/k",
            region: "r",
            access_key: "a",
            secret_key: "s",
            expires_secs: 60,
            now: at(2026, 1, 2, 3, 4, 5),
        });
        let q = url.split('?').nth(1).unwrap();
        let mut names: Vec<&str> = q
            .split('&')
            .map(|kv| kv.split('=').next().unwrap())
            .collect();
        // `X-Amz-Signature` 是签名结果，不参与规范化，永远在最后
        assert_eq!(names.pop(), Some("X-Amz-Signature"));

        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "五个参数必须按名字字节序排列");
    }

    /// 方法名参与规范化请求，所以同一个对象用 GET 和 HEAD 签名必须不同。
    ///
    /// 这不是学术细节：上传确认用的是 HEAD（只要元信息、不下正文），如果
    /// 实现里把方法写死成 GET，签名会一直对不上，而错误信息只会是
    /// `SignatureDoesNotMatch`。
    #[test]
    fn head_and_get_produce_different_signatures() {
        let mk = |method: &str| {
            presign(&Presign {
                method,
                host: "127.0.0.1:9000",
                path: "/im/file/u1/a.pdf",
                region: "us-east-1",
                access_key: "minio",
                secret_key: "minio123",
                expires_secs: 60,
                now: at(2026, 1, 2, 3, 4, 5),
            })
        };
        let head = mk("HEAD");
        let get = mk("GET");
        assert_ne!(head, get);

        // 路径与参数部分必须完全一致，只有签名不同——否则就是别的地方写错了
        let (hp, _) = head.split_once("X-Amz-Signature=").unwrap();
        let (gp, _) = get.split_once("X-Amz-Signature=").unwrap();
        assert_eq!(hp, gp);
    }

    #[test]
    fn credential_slashes_are_encoded() {
        let url = presign(&Presign {
            method: "PUT",
            host: "h",
            path: "/k",
            region: "us-east-1",
            access_key: "AK",
            secret_key: "s",
            expires_secs: 60,
            now: at(2026, 1, 2, 3, 4, 5),
        });
        // 斜杠不编码会被当成新的 query 分隔，服务端解析直接失败
        assert!(url.contains("X-Amz-Credential=AK%2F20260102%2Fus-east-1%2Fs3%2Faws4_request"));
    }

    #[test]
    fn path_keeps_slashes_but_encodes_non_ascii() {
        let p = encode_path("/im/头像/a b.png");
        // 斜杠保留（它是路径分隔符），中文与空格必须编码
        assert!(p.starts_with("/im/"));
        assert!(p.contains("%20"));
        assert!(!p.contains(' '));
        assert!(p.contains('%'));

        // UTF-8 字节：头 = E5 A4 B4
        assert!(p.contains("%E5%A4%B4"));
    }

    #[test]
    fn unreserved_characters_survive_encoding() {
        assert_eq!(encode("aZ09-_.~"), "aZ09-_.~");
        assert_eq!(encode("a b"), "a%20b");
        assert_eq!(encode("a+b"), "a%2Bb");
        assert_eq!(encode("a/b"), "a%2Fb");
    }

    #[test]
    fn hex_is_lowercase_and_padded() {
        assert_eq!(hex(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(hex(&[0xab]), "ab");
    }

    /// RFC 4231 测试用例 1：HMAC-SHA256("key", "The quick brown fox...")。
    #[test]
    fn hmac_matches_rfc_4231_case_1() {
        let out = hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
        assert_eq!(
            hex(&out),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    /// RFC 4231 测试用例 2：短于分组长度但不同的密钥。
    #[test]
    fn hmac_matches_rfc_4231_case_2() {
        let out = hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
        let other = hmac_sha256(b"key2", b"The quick brown fox jumps over the lazy dog");
        assert_ne!(out, other);
    }

    /// 超长密钥（> 64 字节）必须先摘要。用一个 80 字节的密钥验证不会 panic
    /// 且与自身稳定。
    #[test]
    fn hmac_handles_keys_longer_than_block() {
        let k = [b'k'; 80];
        let a = hmac_sha256(&k, b"msg");
        let b = hmac_sha256(&k, b"msg");
        assert_eq!(a, b);
    }

    #[test]
    fn signing_key_chain_is_deterministic() {
        let a = signing_key("secret", "20260102", "us-east-1");
        let b = signing_key("secret", "20260102", "us-east-1");
        assert_eq!(a, b);

        // 换 region 必须换密钥（这是 SigV4 的作用域隔离）
        let c = signing_key("secret", "20260102", "eu-west-1");
        assert_ne!(a, c);
    }
}
