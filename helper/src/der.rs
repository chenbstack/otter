//! 最小的 DER:生成 CSR(P-256、带 SAN),读证书的到期时间和 SAN。只做用得到的那一小部分,不做链校验。
use crate::util::days_from_civil;

fn len(n: usize) -> Vec<u8> {
    if n < 128 {
        vec![n as u8]
    } else if n < 256 {
        vec![0x81, n as u8]
    } else {
        vec![0x82, (n >> 8) as u8, n as u8]
    }
}

pub fn tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut o = vec![tag];
    o.extend(len(body.len()));
    o.extend_from_slice(body);
    o
}

pub fn seq(parts: &[Vec<u8>]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

/// 无符号大整数(去前导 0,最高位为 1 时补 0)
pub fn uint(b: &[u8]) -> Vec<u8> {
    let mut v: Vec<u8> = b.iter().copied().skip_while(|x| *x == 0).collect();
    if v.is_empty() {
        v.push(0);
    }
    if v[0] & 0x80 != 0 {
        v.insert(0, 0);
    }
    tlv(0x02, &v)
}

pub fn bitstr(b: &[u8]) -> Vec<u8> {
    let mut v = vec![0];
    v.extend_from_slice(b);
    tlv(0x03, &v)
}

// OID 的已编码字节(只列用到的)
pub const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
pub const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
pub const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
pub const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
pub const OID_EXT_REQ: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x0e];
pub const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];

pub fn oid(b: &[u8]) -> Vec<u8> {
    tlv(0x06, b)
}

/// 待签名的 CertificationRequestInfo。`pubkey` 是未压缩点(65 字节)
pub fn csr_info(domains: &[String], pubkey: &[u8]) -> Vec<u8> {
    let subject = match domains.first() {
        Some(d) if d.len() <= 64 && !d.starts_with('*') => seq(&[tlv(0x31, &seq(&[oid(OID_CN), tlv(0x0c, d.as_bytes())]))]),
        _ => seq(&[]),
    };
    let spki = seq(&[seq(&[oid(OID_EC_PUBLIC_KEY), oid(OID_P256)]), bitstr(pubkey)]);
    let names: Vec<u8> = domains.iter().flat_map(|d| tlv(0x82, d.as_bytes())).collect();
    let san_ext = seq(&[oid(OID_SAN), tlv(0x04, &tlv(0x30, &names))]);
    let attr = seq(&[oid(OID_EXT_REQ), tlv(0x31, &seq(&[san_ext]))]);
    seq(&[uint(&[0]), subject, spki, tlv(0xa0, &attr)])
}

pub fn csr(info: &[u8], sig_der: &[u8]) -> Vec<u8> {
    seq(&[info.to_vec(), seq(&[oid(OID_ECDSA_SHA256)]), bitstr(sig_der)])
}

/// 读一个 TLV:(tag, 内容, 剩余)
pub fn read(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let l0 = *b.get(1)? as usize;
    let (n, off) = if l0 < 128 {
        (l0, 2)
    } else {
        let k = l0 & 0x7f;
        if k == 0 || k > 3 {
            return None;
        }
        (b.get(2..2 + k)?.iter().fold(0usize, |a, x| a << 8 | *x as usize), 2 + k)
    };
    Some((tag, b.get(off..off + n)?, &b[off + n..]))
}

fn children(mut b: &[u8]) -> Vec<(u8, &[u8])> {
    let mut v = vec![];
    while let Some((t, c, rest)) = read(b) {
        v.push((t, c));
        b = rest;
    }
    v
}

pub struct CertInfo {
    pub not_after: i64,
    pub names: Vec<String>,
    /// 颁发者的 CN(没有 CN 退而取 O),读不出为空
    pub issuer: String,
}

/// 从 Name(RDNSequence)里取 CN,没有就取 O
fn name_text(name: &[u8]) -> String {
    let (mut cn, mut org) = (None, None);
    for (_, rdn) in children(name) {
        for (_, atv) in children(rdn) {
            let p = children(atv);
            if let (Some(o), Some(v)) = (p.first(), p.get(1)) {
                let t = String::from_utf8_lossy(v.1).into_owned();
                if o.1 == [0x55, 0x04, 0x03] {
                    cn = Some(t);
                } else if o.1 == [0x55, 0x04, 0x0a] {
                    org = Some(t);
                }
            }
        }
    }
    cn.or(org).unwrap_or_default()
}

fn parse_time(tag: u8, b: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(b).ok()?;
    let (y, rest) = match tag {
        0x17 => {
            let yy: i64 = s.get(0..2)?.parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let n = |i: usize| -> Option<i64> { rest.get(i..i + 2)?.parse().ok() };
    Some(days_from_civil(y, n(0)?, n(2)?) * 86400 + n(4)? * 3600 + n(6)? * 60 + n(8)?)
}

/// 读叶子证书的 notAfter 和 SAN(dNSName)
pub fn cert_info(der: &[u8]) -> Option<CertInfo> {
    let (_, cert, _) = read(der)?;
    let (_, tbs, _) = read(cert)?;
    let f = children(tbs);
    let mut i = 0;
    if f.get(i)?.0 == 0xa0 {
        i += 1; // version
    }
    // serial, sigalg, issuer, validity, subject, spki
    let issuer = name_text(f.get(i + 2)?.1);
    let validity = f.get(i + 3)?;
    let times = children(validity.1);
    let not_after = parse_time(times.get(1)?.0, times.get(1)?.1)?;
    let mut names = vec![];
    for (t, c) in f.iter().skip(i + 6) {
        if *t != 0xa3 {
            continue;
        }
        let (_, exts, _) = read(c)?;
        for (_, e) in children(exts) {
            let parts = children(e);
            if parts.first().map(|p| p.1) == Some(OID_SAN) {
                let val = parts.last()?.1; // OCTET STRING
                let (_, gn, _) = read(val)?;
                for (gt, g) in children(gn) {
                    if gt == 0x82 {
                        names.push(String::from_utf8_lossy(g).into_owned());
                    }
                }
            }
        }
    }
    Some(CertInfo { not_after, names, issuer })
}

/// 证书里的公钥(SubjectPublicKeyInfo 的 BIT STRING 内容):EC 是未压缩点,RSA 是 RSAPublicKey
pub fn cert_pubkey(der: &[u8]) -> Option<Vec<u8>> {
    let (_, cert, _) = read(der)?;
    let (_, tbs, _) = read(cert)?;
    let f = children(tbs);
    let i = if f.first()?.0 == 0xa0 { 1 } else { 0 };
    let spki = children(f.get(i + 5)?.1);
    let bits = spki.get(1)?;
    (bits.0 == 0x03).then(|| bits.1.get(1..).map(|b| b.to_vec()))?
}

const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// 从私钥 DER 里取出和 `cert_pubkey` 同格式的公钥。`label` 是 PEM 的标签:
/// `PRIVATE KEY`(PKCS#8)、`RSA PRIVATE KEY`(PKCS#1)、`EC PRIVATE KEY`(SEC1)。认不出(加密、Ed25519 等)返回 None
pub fn key_pubkey(label: &str, der: &[u8]) -> Option<Vec<u8>> {
    match label {
        "RSA PRIVATE KEY" => rsa_pub(der),
        "EC PRIVATE KEY" => sec1_pub(der),
        "PRIVATE KEY" => {
            let (_, body, _) = read(der)?;
            let f = children(body);
            let alg = children(f.get(1)?.1);
            let inner = f.get(2)?;
            if inner.0 != 0x04 {
                return None;
            }
            match alg.first()?.1 {
                o if o == OID_RSA => rsa_pub(inner.1),
                o if o == OID_EC_PUBLIC_KEY => sec1_pub(inner.1),
                _ => None,
            }
        }
        _ => None,
    }
}

/// PKCS#1 RSAPrivateKey → RSAPublicKey(n、e)
fn rsa_pub(der: &[u8]) -> Option<Vec<u8>> {
    let (_, body, _) = read(der)?;
    let f = children(body);
    let (n, e) = (f.get(1)?, f.get(2)?);
    (n.0 == 0x02 && e.0 == 0x02).then(|| seq(&[tlv(0x02, n.1), tlv(0x02, e.1)]))
}

/// SEC1 ECPrivateKey 里带的公钥([1] BIT STRING)
fn sec1_pub(der: &[u8]) -> Option<Vec<u8>> {
    let (_, body, _) = read(der)?;
    for (t, c) in children(body) {
        if t == 0xa1 {
            let (bt, bits, _) = read(c)?;
            return (bt == 0x03).then(|| bits.get(1..).map(|b| b.to_vec()))?;
        }
    }
    None
}

fn utc(secs: i64) -> Vec<u8> {
    let (y, m, d) = crate::util::civil_from_days(secs.div_euclid(86400));
    let s = secs.rem_euclid(86400);
    // 2050 年以前用 UTCTime,之后用 GeneralizedTime(RFC 5280)
    if y < 2050 {
        tlv(0x17, format!("{:02}{m:02}{d:02}{:02}{:02}{:02}Z", y % 100, s / 3600, s % 3600 / 60, s % 60).as_bytes())
    } else {
        tlv(0x18, format!("{y:04}{m:02}{d:02}{:02}{:02}{:02}Z", s / 3600, s % 3600 / 60, s % 60).as_bytes())
    }
}

/// 自签证书的待签名部分(TBS):P-256、ecdsa-with-SHA256、主题 CN=第一个域名、带 SAN、v3
pub fn selfsigned_tbs(domains: &[String], pubkey: &[u8], serial: &[u8], not_before: i64, not_after: i64) -> Vec<u8> {
    let name = match domains.first() {
        Some(d) if d.len() <= 64 && !d.starts_with('*') => seq(&[tlv(0x31, &seq(&[oid(OID_CN), tlv(0x0c, d.as_bytes())]))]),
        _ => seq(&[]),
    };
    let spki = seq(&[seq(&[oid(OID_EC_PUBLIC_KEY), oid(OID_P256)]), bitstr(pubkey)]);
    let names: Vec<u8> = domains.iter().flat_map(|d| tlv(0x82, d.as_bytes())).collect();
    let san = seq(&[oid(OID_SAN), tlv(0x04, &tlv(0x30, &names))]);
    // basicConstraints CA:FALSE 可省;留 SAN 就够 nginx 和浏览器(提示自签)用
    let exts = tlv(0xa3, &seq(&[san]));
    seq(&[
        tlv(0xa0, &uint(&[2])),
        uint(serial),
        seq(&[oid(OID_ECDSA_SHA256)]),
        name.clone(),
        seq(&[utc(not_before), utc(not_after)]),
        name,
        spki,
        exts,
    ])
}

pub fn certificate(tbs: &[u8], sig_der: &[u8]) -> Vec<u8> {
    seq(&[tbs.to_vec(), seq(&[oid(OID_ECDSA_SHA256)]), bitstr(sig_der)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths() {
        assert_eq!(tlv(4, &[1; 3]), vec![4, 3, 1, 1, 1]);
        assert_eq!(&tlv(4, &[0; 200])[..3], &[4, 0x81, 200]);
        assert_eq!(&tlv(4, &[0; 300])[..4], &[4, 0x82, 1, 44]);
    }

    #[test]
    fn integers() {
        assert_eq!(uint(&[0, 0, 0x7f]), vec![2, 1, 0x7f]);
        assert_eq!(uint(&[0x80, 1]), vec![2, 3, 0, 0x80, 1]);
        assert_eq!(uint(&[0, 0]), vec![2, 1, 0]);
    }

    #[test]
    fn read_roundtrip() {
        let s = seq(&[uint(&[5]), tlv(0x0c, b"hi")]);
        let (t, c, rest) = read(&s).unwrap();
        assert_eq!((t, rest.len()), (0x30, 0));
        assert_eq!(children(c).len(), 2);
        assert!(read(&[0x30, 5, 1]).is_none());
    }
}
