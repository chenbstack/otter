//! 存储配置:`/opt/otter/secrets/storage-<id>.env`,KEY=VALUE 每行一条(root 0600,由 App 写入)。
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq)]
pub struct Store {
    /// 形如 `https://oss-cn-hangzhou.aliyuncs.com`、`http://127.0.0.1:9000`
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// 桶内统一前缀,没有前后斜杠;可为空
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
    /// true:`endpoint/bucket/key`;false:`bucket.endpoint/key`
    pub path_style: bool,
}

pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn secrets_dir() -> PathBuf {
    std::env::var_os("OTTER_SECRETS_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/opt/otter/secrets"))
}

pub fn load(id: &str) -> Result<Store, String> {
    load_with(id, true)
}

/// 列桶用:配置里可以没有 BUCKET
pub fn load_service(id: &str) -> Result<Store, String> {
    load_with(id, false)
}

fn load_with(id: &str, need_bucket: bool) -> Result<Store, String> {
    if !valid_id(id) {
        return Err(format!("存储编号不合法: {id}"));
    }
    let path = secrets_dir().join(format!("storage-{id}.env"));
    let text = std::fs::read_to_string(&path).map_err(|e| format!("读不了 {}: {e}", path.display()))?;
    parse_with(&text, need_bucket)
}

fn unquote(v: &str) -> &str {
    let v = v.trim();
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

pub fn parse(text: &str) -> Result<Store, String> {
    parse_with(text, true)
}

fn parse_with(text: &str, need_bucket: bool) -> Result<Store, String> {
    let mut m = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            m.insert(k.trim().to_string(), unquote(v).to_string());
        }
    }
    let get = |k: &str| m.get(k).cloned().unwrap_or_default();
    let need = |k: &str| {
        let v = get(k);
        if v.is_empty() { Err(format!("配置里缺少 {k}")) } else { Ok(v) }
    };
    let endpoint = need("ENDPOINT")?.trim_end_matches('/').to_string();
    if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
        return Err("ENDPOINT 要以 http:// 或 https:// 开头".into());
    }
    let region = match get("REGION") {
        r if r.is_empty() => "us-east-1".to_string(),
        r => r,
    };
    Ok(Store {
        endpoint,
        region,
        bucket: if need_bucket { need("BUCKET")? } else { get("BUCKET") },
        prefix: get("PREFIX").trim_matches('/').to_string(),
        access_key: need("ACCESS_KEY")?,
        secret_key: need("SECRET_KEY")?,
        path_style: matches!(get("PATH_STYLE").as_str(), "1" | "true" | "yes"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_file() {
        let s = parse("# 注释\nENDPOINT=https://oss-cn-hangzhou.aliyuncs.com/\nBUCKET=\"b\"\nPREFIX=/otter/db/\nACCESS_KEY=ak\nSECRET_KEY='s=k'\nPATH_STYLE=1\n").unwrap();
        assert_eq!(s.endpoint, "https://oss-cn-hangzhou.aliyuncs.com");
        assert_eq!((s.region.as_str(), s.bucket.as_str(), s.prefix.as_str()), ("us-east-1", "b", "otter/db"));
        assert_eq!(s.secret_key, "s=k");
        assert!(s.path_style);
    }

    #[test]
    fn rejects_bad_config() {
        assert!(parse("ENDPOINT=x\nBUCKET=b\nACCESS_KEY=a\nSECRET_KEY=s").is_err());
        assert!(parse("ENDPOINT=http://h\nACCESS_KEY=a\nSECRET_KEY=s").unwrap_err().contains("BUCKET"));
    }

    #[test]
    fn validates_id() {
        assert!(valid_id("a1-b_2"));
        assert!(!valid_id("../x") && !valid_id("") && !valid_id("a b"));
    }
}
