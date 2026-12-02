//! 密钥:P-256(ECDSA),账号密钥和证书私钥都用它(决策 0017)。基于 ring。
use crate::{b64, der, util::*};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};

pub struct Key {
    pkcs8: Vec<u8>,
    fixed: EcdsaKeyPair,
    asn1: EcdsaKeyPair,
}

impl Key {
    pub fn generate() -> R<Key> {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).map_err(|_| op("生成密钥失败"))?;
        Key::from_pkcs8(doc.as_ref())
    }

    pub fn from_pkcs8(p: &[u8]) -> R<Key> {
        let rng = SystemRandom::new();
        let bad = |_| cfg("密钥文件不是 P-256 的 PKCS#8 私钥(旧的 RSA 账号需要重新注册)");
        Ok(Key {
            pkcs8: p.to_vec(),
            fixed: EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, p, &rng).map_err(bad)?,
            asn1: EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, p, &rng).map_err(bad)?,
        })
    }

    pub fn from_pem(text: &str) -> R<Key> {
        Key::from_pkcs8(&pem_decode(text, "PRIVATE KEY").ok_or_else(|| cfg("密钥文件不是 PKCS#8 PEM"))?)
    }

    pub fn to_pem(&self) -> String {
        pem_encode("PRIVATE KEY", &self.pkcs8)
    }

    /// JWS 用的 r||s(64 字节)
    pub fn sign(&self, msg: &[u8]) -> R<Vec<u8>> {
        self.fixed.sign(&SystemRandom::new(), msg).map(|s| s.as_ref().to_vec()).map_err(|_| op("签名失败"))
    }

    /// 未压缩公钥点(04 || x || y,65 字节)
    pub fn public(&self) -> &[u8] {
        self.fixed.public_key().as_ref()
    }

    /// RFC 7638 的规范 JWK(成员按字母序,无空白)
    pub fn jwk(&self) -> String {
        let p = self.public();
        format!(r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#, b64::url(&p[1..33]), b64::url(&p[33..65]))
    }

    pub fn thumbprint(&self) -> String {
        b64::url(ring::digest::digest(&ring::digest::SHA256, self.jwk().as_bytes()).as_ref())
    }

    /// ASN.1 DER 格式的 ECDSA 签名(X.509 用)
    pub fn sign_asn1(&self, msg: &[u8]) -> R<Vec<u8>> {
        self.asn1.sign(&SystemRandom::new(), msg).map(|s| s.as_ref().to_vec()).map_err(|_| op("签名失败"))
    }

    /// 给定域名生成 DER 格式的 CSR
    pub fn csr(&self, domains: &[String]) -> R<Vec<u8>> {
        let info = der::csr_info(domains, self.public());
        let sig = self.asn1.sign(&SystemRandom::new(), &info).map_err(|_| op("CSR 签名失败"))?;
        Ok(der::csr(&info, sig.as_ref()))
    }
}

pub fn pem_encode(label: &str, data: &[u8]) -> String {
    let b = b64::std(data);
    let mut s = format!("-----BEGIN {label}-----\n");
    for c in b.as_bytes().chunks(64) {
        s.push_str(std::str::from_utf8(c).unwrap_or(""));
        s.push('\n');
    }
    s + &format!("-----END {label}-----\n")
}

/// 取第一个 `label` 块的 DER
pub fn pem_decode(text: &str, label: &str) -> Option<Vec<u8>> {
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let a = text.find(&begin)? + begin.len();
    let b = text[a..].find(&end)? + a;
    b64::decode(&text[a..b]).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_roundtrip_and_jwk() {
        let k = Key::generate().unwrap();
        let k2 = Key::from_pem(&k.to_pem()).unwrap();
        assert_eq!(k.public(), k2.public());
        assert_eq!(k.public().len(), 65);
        assert_eq!(k.thumbprint(), k2.thumbprint());
        assert!(k.jwk().starts_with(r#"{"crv":"P-256","kty":"EC","x":""#));
        assert_eq!(k.sign(b"x").unwrap().len(), 64);
        assert!(Key::from_pem("nope").is_err());
    }

    #[test]
    fn pem_roundtrip() {
        let d: Vec<u8> = (0..200u8).collect();
        let p = pem_encode("CERTIFICATE", &d);
        assert!(p.lines().all(|l| l.len() <= 64 || l.starts_with("-----")));
        assert_eq!(pem_decode(&p, "CERTIFICATE").unwrap(), d);
        assert!(pem_decode(&p, "PRIVATE KEY").is_none());
    }

    /// CSR 用 openssl 校验签名和 SAN(只在本机装了 openssl 时跑)
    #[test]
    fn csr_verifies_with_openssl() {
        let Ok(out) = std::process::Command::new("openssl").arg("version").output() else { return };
        if !out.status.success() {
            return;
        }
        let k = Key::generate().unwrap();
        let der = k.csr(&["example.com".into(), "*.example.com".into()]).unwrap();
        let dir = std::env::temp_dir().join(format!("otter-csr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("r.csr");
        std::fs::write(&f, pem_encode("CERTIFICATE REQUEST", &der)).unwrap();
        let o = std::process::Command::new("openssl").args(["req", "-in"]).arg(&f).args(["-noout", "-verify", "-text"]).output().unwrap();
        let text = String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr);
        std::fs::remove_dir_all(&dir).ok();
        assert!(o.status.success(), "{text}");
        assert!(text.contains("verify OK"), "{text}");
        assert!(text.contains("DNS:example.com") && text.contains("DNS:*.example.com"), "{text}");
        assert!(text.contains("CN") && text.contains("example.com"), "{text}");
    }
}
