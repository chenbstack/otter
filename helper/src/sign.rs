//! AWS Signature V4(S3 用):只做签名,不碰网络。
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hmac(key: &[u8], data: &str) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(key).expect("HMAC 接受任意长度密钥");
    m.update(data.as_bytes());
    m.finalize().into_bytes().to_vec()
}

/// RFC 3986 编码:只放过 `A-Za-z0-9-._~`;`slash` 为 true 时 `/` 也原样保留(路径用)
pub fn uri_encode(s: &str, slash: bool) -> String {
    let mut o = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => o.push(b as char),
            b'/' if slash => o.push('/'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

/// 一次请求要签名的内容。`path` 是未编码的绝对路径;`query` 是未编码的键值;
/// `headers` 是除 host、x-amz-date、x-amz-content-sha256 以外要签名的头(小写名)
pub struct Req<'a> {
    pub method: &'a str,
    pub host: &'a str,
    pub path: &'a str,
    pub query: &'a [(String, String)],
    pub headers: &'a [(String, String)],
    pub payload_sha256: &'a str,
    pub amz_date: &'a str,
    pub region: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
}

pub fn canonical_query(q: &[(String, String)]) -> String {
    let mut v: Vec<(String, String)> = q.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
    v.sort();
    v.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// 返回 `Authorization` 头的值
pub fn authorization(r: &Req) -> String {
    let mut hs: Vec<(String, String)> = r.headers.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_string())).collect();
    hs.push(("host".into(), r.host.into()));
    hs.push(("x-amz-content-sha256".into(), r.payload_sha256.into()));
    hs.push(("x-amz-date".into(), r.amz_date.into()));
    hs.sort();
    let canon_headers: String = hs.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let signed = hs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let canon = format!("{}\n{}\n{}\n{}\n{}\n{}", r.method, uri_encode(r.path, true), canonical_query(r.query), canon_headers, signed, r.payload_sha256);
    let day = &r.amz_date[..8];
    let scope = format!("{day}/{}/s3/aws4_request", r.region);
    let to_sign = format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{}", r.amz_date, sha256_hex(canon.as_bytes()));
    let k = hmac(format!("AWS4{}", r.secret_key).as_bytes(), day);
    let k = hmac(&k, r.region);
    let k = hmac(&k, "s3");
    let k = hmac(&k, "aws4_request");
    let sig = hex(&hmac(&k, &to_sign));
    format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}", r.access_key)
}

/// 1970 年起的秒数 → `YYYYMMDDTHHMMSSZ`
pub fn amz_date(secs: u64) -> String {
    let (y, m, d) = civil(secs / 86400);
    let s = secs % 86400;
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z", s / 3600, s % 3600 / 60, s % 60)
}

/// 从 1970-01-01 起的天数得到公历年月日(Howard Hinnant 的算法)
fn civil(days: u64) -> (u64, u64, u64) {
    let z = days + 719468;
    let era = z / 146097;
    let doe = z % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(m <= 2), m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AWS 文档里的 GET Object(带 Range)示例
    #[test]
    fn matches_aws_documented_signature() {
        let q: [(String, String); 0] = [];
        let h = [("range".to_string(), "bytes=0-9".to_string())];
        let r = Req {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/test.txt",
            query: &q,
            headers: &h,
            payload_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            amz_date: "20130524T000000Z",
            region: "us-east-1",
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        };
        assert_eq!(
            authorization(&r),
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    /// AWS 文档里的 List Objects 示例(带查询参数)
    #[test]
    fn matches_aws_documented_list_signature() {
        let q = [("max-keys".to_string(), "2".to_string()), ("prefix".to_string(), "J".to_string())];
        let r = Req {
            method: "GET",
            host: "examplebucket.s3.amazonaws.com",
            path: "/",
            query: &q,
            headers: &[],
            payload_sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            amz_date: "20130524T000000Z",
            region: "us-east-1",
            access_key: "AKIAIOSFODNN7EXAMPLE",
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        };
        assert!(authorization(&r).ends_with("Signature=34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7"));
    }

    #[test]
    fn encodes_uri() {
        assert_eq!(uri_encode("a b/c~d.e-f_g", true), "a%20b/c~d.e-f_g");
        assert_eq!(uri_encode("a/b", false), "a%2Fb");
        assert_eq!(uri_encode("库_1", false), "%E5%BA%93_1");
    }

    #[test]
    fn formats_date() {
        assert_eq!(amz_date(0), "19700101T000000Z");
        assert_eq!(amz_date(1369353600), "20130524T000000Z");
        // 闰日
        assert_eq!(amz_date(1709210096), "20240229T123456Z");
    }

    #[test]
    fn canonical_query_sorts() {
        let q = [("uploads".to_string(), String::new()), ("a b".to_string(), "x/y".to_string())];
        assert_eq!(canonical_query(&q), "a%20b=x%2Fy&uploads=");
    }
}
