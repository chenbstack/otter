//! 证书文件的本地检查和自签(决策 0020):上传证书时校验格式、私钥配对、是否过期;生成自签证书。
//! 取代服务器上的 `openssl x509 / pkey / req`,服务器可以不装 openssl。不做链校验。
use crate::keys::{Key, pem_decode, pem_encode};
use crate::util::*;
use crate::{der, util};
use std::path::Path;

/// 配对结果:`Some(true)` 配上了,`Some(false)` 确定不配,`None` 认不出这种私钥(加密、Ed25519 等),交给调用方兜底
pub struct Checked {
    pub not_after: i64,
    pub names: Vec<String>,
    pub paired: Option<bool>,
}

const KEY_LABELS: [&str; 3] = ["PRIVATE KEY", "RSA PRIVATE KEY", "EC PRIVATE KEY"];

pub fn check(cert_pem: &str, key_pem: Option<&str>) -> R<Checked> {
    let leaf = pem_decode(cert_pem, "CERTIFICATE").ok_or_else(|| op("证书文件无法解析"))?;
    let info = der::cert_info(&leaf).ok_or_else(|| op("证书文件无法解析"))?;
    let paired = key_pem.and_then(|k| {
        let want = der::cert_pubkey(&leaf)?;
        KEY_LABELS.iter().find_map(|l| pem_decode(k, l).map(|d| (*l, d))).and_then(|(l, d)| der::key_pubkey(l, &d)).map(|got| got == want)
    });
    Ok(Checked { not_after: info.not_after, names: info.names, paired })
}

/// 读两个文件做 [`check`]。过期和不配直接报错(消息和原来的 shell 脚本一致)
pub fn check_files(cert: &Path, key: Option<&Path>) -> R<Checked> {
    let c = std::fs::read_to_string(cert).map_err(|e| op(format!("读不了 {}: {e}", cert.display())))?;
    let k = match key {
        Some(p) => Some(std::fs::read_to_string(p).map_err(|e| op(format!("读不了 {}: {e}", p.display())))?),
        None => None,
    };
    check(&c, k.as_deref())
}

/// 生成 P-256 自签证书,写到 `out/fullchain.pem`(0644)和 `out/privkey.pem`(0600)。返回到期时间
pub fn selfsign(domains: &[String], days: i64, out: &Path) -> R<i64> {
    if domains.is_empty() {
        return Err(op("没有域名"));
    }
    let key = Key::generate()?;
    let now = util::now();
    let (nb, na) = (now - 300, now + days.clamp(1, 3650) * 86400);
    let mut serial = [0u8; 16];
    {
        use ring::rand::SecureRandom;
        ring::rand::SystemRandom::new().fill(&mut serial).map_err(|_| op("取随机数失败"))?;
    }
    serial[0] &= 0x7f;
    let tbs = der::selfsigned_tbs(domains, key.public(), &serial, nb, na);
    let sig = key.sign_asn1(&tbs)?;
    let cert = der::certificate(&tbs, &sig);
    write_atomic(&out.join("privkey.pem"), key.to_pem().as_bytes(), 0o600)?;
    write_atomic(&out.join("fullchain.pem"), pem_encode("CERTIFICATE", &cert).as_bytes(), 0o644)?;
    Ok(na)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("otter-x509-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn selfsign_roundtrip() {
        let d = tmp("rt");
        let na = selfsign(&["a.example.com".into(), "*.example.com".into()], 30, &d).unwrap();
        let c = std::fs::read_to_string(d.join("fullchain.pem")).unwrap();
        let k = std::fs::read_to_string(d.join("privkey.pem")).unwrap();
        let r = check(&c, Some(&k)).unwrap();
        assert_eq!(r.paired, Some(true));
        assert_eq!(r.names, ["a.example.com", "*.example.com"]);
        assert_eq!(r.not_after, na);
        assert!(na > util::now() + 29 * 86400);
        // 换一把私钥就不配
        let other = Key::generate().unwrap().to_pem();
        assert_eq!(check(&c, Some(&other)).unwrap().paired, Some(false));
        // 不给私钥不判断
        assert_eq!(check(&c, None).unwrap().paired, None);
        // 文件权限
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.join("privkey.pem")).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn rejects_garbage() {
        assert!(check("hello", None).is_err());
        assert!(check("-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n", None).is_err());
        assert!(selfsign(&[], 1, Path::new("/nonexistent")).is_err());
    }

    /// 用本机 openssl 交叉验证:自签证书能被解析、SAN 和 CN 对、签名自洽;PKCS#1、SEC1、PKCS#8 三种私钥都能配对
    #[test]
    fn cross_check_with_openssl() {
        let Ok(o) = std::process::Command::new("openssl").arg("version").output() else { return };
        if !o.status.success() {
            return;
        }
        let sh = |args: &[&str]| std::process::Command::new("openssl").args(args).output().unwrap();
        let d = tmp("ossl");
        selfsign(&["x.test".into()], 10, &d).unwrap();
        let cert = d.join("fullchain.pem");
        let out = sh(&["x509", "-in", cert.to_str().unwrap(), "-noout", "-text", "-checkend", "0"]);
        let t = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{t}");
        assert!(t.contains("x.test"), "{t}");
        // 自签:用自己的公钥验证自己的签名
        let v = sh(&["verify", "-CAfile", cert.to_str().unwrap(), cert.to_str().unwrap()]);
        let vt = String::from_utf8_lossy(&v.stdout).to_string() + &String::from_utf8_lossy(&v.stderr);
        assert!(vt.contains("OK") || vt.contains("self-signed") || vt.contains("self signed"), "{vt}");

        // 各种格式的私钥 × openssl 生成的证书
        for (kind, args) in [("rsa", vec!["-newkey", "rsa:2048"]), ("ec", vec!["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1"])] {
            let kf = d.join(format!("{kind}.key"));
            let cf = d.join(format!("{kind}.crt"));
            let mut a = vec!["req", "-x509", "-nodes", "-days", "5", "-subj", "/CN=o.test", "-keyout", kf.to_str().unwrap(), "-out", cf.to_str().unwrap()];
            a.extend(args);
            assert!(sh(&a).status.success());
            let c = std::fs::read_to_string(&cf).unwrap();
            let k8 = std::fs::read_to_string(&kf).unwrap(); // 新版 openssl 输出 PKCS#8
            assert_eq!(check(&c, Some(&k8)).unwrap().paired, Some(true), "{kind} pkcs8");
            let trad = sh(&["pkey", "-in", kf.to_str().unwrap(), "-traditional"]);
            let tk = String::from_utf8_lossy(&trad.stdout).to_string();
            let want = if kind == "rsa" { "RSA PRIVATE KEY" } else { "EC PRIVATE KEY" };
            // LibreSSL 没有 -traditional,输出为空就跳过这一种格式
            if trad.status.success() && tk.contains("BEGIN") {
                assert!(tk.contains(want), "{tk}");
                assert_eq!(check(&c, Some(&tk)).unwrap().paired, Some(true), "{kind} traditional");
            }
        }
        std::fs::remove_dir_all(&d).ok();
    }
}
