//! 高性能零正则日志解析器：SSH 认证失败日志 + OpenResty/Nginx access log。

use std::net::IpAddr;

/// 常见恶意探测路径前缀/关键字（统一小写匹配）
const BUILTIN_PROBE_PATTERNS: &[&str] = &[
    "/.env",
    "/.git/",
    "/.git/config",
    "/.svn/",
    "/.ds_store",
    "/wp-login.php",
    "/wp-admin",
    "/xmlrpc.php",
    "/phpmyadmin",
    "/pma/",
    "/myadmin",
    "/cgi-bin/",
    "/vendor/phpunit",
    "/eval-stdin.php",
    "/boaform/",
    "/actuator/",
    "/manager/html",
    "/solr/admin",
    "/hudson",
    "/HNAP1",
    "/nmaplowercheck",
    "/backup.sql",
    "/dump.sql",
    "/db.sql",
    "/phpinfo.php",
    "/shell.php",
    "/c99.php",
];

/// 解析单行 SSH / PAM 日志，命中失败模式时返回来源 IP。
pub fn parse_ssh_line(line: &str) -> Option<IpAddr> {
    // 1. OpenSSH 标准失败模式
    let is_ssh_fail = line.contains("Failed password for ")
        || line.contains("Invalid user ")
        || line.contains("maximum authentication attempts exceeded for ")
        || line.contains("Disconnected from authenticating user ")
        || line.contains("Disconnected from invalid user ")
        || line.contains("Connection closed by authenticating user ")
        || line.contains("Connection closed by invalid user ")
        || line.contains("Did not receive identification string from ")
        || line.contains("Bad protocol version identification ")
        || line.contains("Unable to negotiate with ");

    if is_ssh_fail {
        if let Some(ip) = extract_ip_after_keyword(line, " from ") {
            return Some(ip);
        }
        if let Some(ip) = extract_ip_after_keyword(line, " with ") {
            return Some(ip);
        }
        // OpenSSH 9.x: `Connection closed by authenticating user root 203.0.113.5 port 12345 [preauth]`
        if let Some(ip) = extract_ip_before_keyword(line, " port ") {
            return Some(ip);
        }
    }

    // 2. PAM 认证失败: `authentication failure; ... rhost=1.2.3.4`
    if line.contains("authentication failure") {
        if let Some(ip) = extract_ip_after_keyword(line, "rhost=") {
            return Some(ip);
        }
    }

    None
}

fn extract_ip_before_keyword(line: &str, kw: &str) -> Option<IpAddr> {
    let pos = line.rfind(kw)?;
    let before = line[..pos].trim_end();
    let token = before
        .rsplit(|c: char| c.is_whitespace())
        .next()?
        .trim_matches(|c| c == '[' || c == ']' || c == '"' || c == '\'');
    token.parse::<IpAddr>().ok()
}

fn extract_ip_after_keyword(line: &str, kw: &str) -> Option<IpAddr> {
    // 从后往前找最后一个关键字（例如用户名里可能带空格）
    let pos = line.rfind(kw)?;
    let rest = &line[pos + kw.len()..];
    let token = rest
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';' || c == ')')
        .next()?
        .trim_matches(|c| c == '[' || c == ']' || c == '"' || c == '\'');
    // 去掉可能的端口后缀（仅限 IPv4:port；IPv6 通常用 [] 或空格分隔）
    if let Ok(ip) = token.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Some((host, _port)) = token.rsplit_once(':') {
        if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
            return Some(ip);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NginxHit {
    pub ip: IpAddr,
    pub method: String,
    pub path: String,
    pub status: u16,
}

/// 解析 OpenResty / Nginx combined/main access log：
/// `1.2.3.4 - - [12/Dec/2026:13:50:12 +0000] "GET /.env HTTP/1.1" 404 153 "-" "curl/8.0" 0.001`
pub fn parse_nginx_line(line: &str) -> Option<NginxHit> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ip_str = trimmed.split_whitespace().next()?;
    let ip: IpAddr = ip_str.parse().ok()?;

    // 找到请求行 `"METHOD /path HTTP/x.x"`
    let q1 = trimmed.find('"')?;
    let after_q1 = &trimmed[q1 + 1..];
    let q2 = after_q1.find('"')?;
    let req = &after_q1[..q2];
    let mut req_parts = req.split_whitespace();
    let method = req_parts.next()?.to_string();
    let raw_path = req_parts.next()?;
    // 去掉 query string 以便规则匹配
    let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();

    // 引号后的第一个数字即 HTTP 状态码
    let after_req = after_q1[q2 + 1..].trim_start();
    let status_str = after_req.split_whitespace().next()?;
    let status: u16 = status_str.parse().ok()?;

    Some(NginxHit {
        ip,
        method,
        path,
        status,
    })
}

/// 判断请求路径是否命中敏感探测模式
pub fn is_sensitive_probe(path: &str, extra_patterns: &[String]) -> bool {
    let lower = path.to_ascii_lowercase();
    for pat in BUILTIN_PROBE_PATTERNS {
        if lower == *pat || lower.starts_with(pat) || lower.contains(pat) {
            return true;
        }
    }
    for pat in extra_patterns {
        let p = pat.trim().to_ascii_lowercase();
        if !p.is_empty() && lower.contains(&p) {
            return true;
        }
    }
    false
}

/// 判断是否为高频异常扫描状态码
pub fn is_scan_status(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 444)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_various_ssh_lines() {
        assert_eq!(
            parse_ssh_line("2026-12-13T01:02:03+0800 host sshd[1234]: Failed password for root from 198.51.100.7 port 54321 ssh2"),
            Some("198.51.100.7".parse().unwrap())
        );
        assert_eq!(
            parse_ssh_line("Dec 13 01:02:03 srv sshd[99]: Invalid user admin from 2001:db8::9 port 44444"),
            Some("2001:db8::9".parse().unwrap())
        );
        assert_eq!(
            parse_ssh_line("Dec 13 01:02:03 srv sshd[99]: Connection closed by authenticating user root 203.0.113.5 port 12345 [preauth]"),
            Some("203.0.113.5".parse().unwrap())
        );
        assert_eq!(
            parse_ssh_line("Dec 13 01:02:03 srv sshd[99]: pam_unix(sshd:auth): authentication failure; logname= uid=0 euid=0 tty=ssh ruser= rhost=192.0.2.88 user=root"),
            Some("192.0.2.88".parse().unwrap())
        );
        assert_eq!(
            parse_ssh_line("Dec 13 01:02:03 srv sshd[99]: Accepted publickey for root from 198.51.100.7 port 55555 ssh2"),
            None
        );
    }

    #[test]
    fn parse_nginx_access_and_probe() {
        let line = r#"198.51.100.9 - - [12/Dec/2026:13:50:12 +0000] "GET /.env?foo=1 HTTP/2.0" 404 153 "-" "Mozilla/5.0" 0.002"#;
        let hit = parse_nginx_line(line).expect("should parse nginx line");
        assert_eq!(hit.ip, "198.51.100.9".parse::<IpAddr>().unwrap());
        assert_eq!(hit.method, "GET");
        assert_eq!(hit.path, "/.env");
        assert_eq!(hit.status, 404);
        assert!(is_sensitive_probe(&hit.path, &[]));
        assert!(is_scan_status(hit.status));
        assert!(!is_sensitive_probe("/api/v1/health", &[]));
    }
}
