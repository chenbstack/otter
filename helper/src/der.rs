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
    Some(CertInfo { not_after, names })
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
