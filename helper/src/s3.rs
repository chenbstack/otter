//! S3 兼容客户端:HEAD / PUT / 分片上传 / GET / 列表 / 删除。每个请求最多重试 3 次(网络错误、5xx)。
use crate::config::Store;
use crate::sign::{self, Req};
use std::io::{Read, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 单次 PUT 的上限,也是分片大小的下限
pub const PART_MIN: u64 = 16 * 1024 * 1024;
const MAX_PARTS: u64 = 9000;

#[derive(Debug)]
pub struct Err {
    /// 退出码:3 连不上或认证失败,4 操作失败
    pub code: i32,
    pub msg: String,
}

impl Err {
    fn net(msg: impl Into<String>) -> Self {
        Err { code: 3, msg: msg.into() }
    }
    fn op(msg: impl Into<String>) -> Self {
        Err { code: 4, msg: msg.into() }
    }
}

impl From<Err> for (i32, String) {
    fn from(e: Err) -> Self {
        (e.code, e.msg)
    }
}

pub struct Object {
    /// 相对存储前缀的键
    pub key: String,
    pub size: u64,
    /// 形如 2026-11-28T05:40:58.000Z,字符串比较即时间先后
    pub modified: String,
}

pub struct Client {
    st: Store,
    agent: ureq::Agent,
}

struct Resp {
    status: u16,
    etag: Option<String>,
    length: Option<u64>,
    body: ureq::Body,
}

impl Client {
    pub fn new(st: Store) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(15)))
            .timeout_global(Some(Duration::from_secs(1800)))
            .user_agent("otter-helper")
            .build()
            .new_agent();
        Client { st, agent }
    }

    /// 相对键 → 桶内完整键(拼上前缀)
    pub fn full_key(&self, key: &str) -> Result<String, Err> {
        let key = key.trim_matches('/');
        if key.is_empty() || key.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
            return Err(Err { code: 2, msg: format!("键不合法: {key}") });
        }
        Ok(if self.st.prefix.is_empty() { key.to_string() } else { format!("{}/{key}", self.st.prefix) })
    }

    fn strip_prefix<'a>(&self, full: &'a str) -> &'a str {
        if self.st.prefix.is_empty() { full } else { full.strip_prefix(self.st.prefix.as_str()).map(|s| s.trim_start_matches('/')).unwrap_or(full) }
    }

    /// (协议://主机, host 头, 签名用路径)
    fn target(&self, key: &str) -> (String, String, String) {
        let (scheme, host) = self.st.endpoint.split_once("://").unwrap_or(("https", &self.st.endpoint));
        if self.st.bucket.is_empty() {
            // 服务级请求(列桶):直接请求 endpoint 本身
            (format!("{scheme}://{host}"), host.to_string(), "/".to_string())
        } else if self.st.path_style {
            (format!("{scheme}://{host}"), host.to_string(), format!("/{}/{key}", self.st.bucket))
        } else {
            let h = format!("{}.{host}", self.st.bucket);
            (format!("{scheme}://{h}"), h, format!("/{key}"))
        }
    }

    fn call(&self, method: &str, key: &str, query: &[(String, String)], extra: &[(String, String)], body: &[u8]) -> Result<Resp, Err> {
        let (base, host, path) = self.target(key);
        let payload = sign::sha256_hex(body);
        let mut last = Err::net("没有发出请求");
        for attempt in 0..4u32 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_secs(1 << (attempt - 1)));
            }
            let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let date = sign::amz_date(secs);
            let auth = sign::authorization(&Req {
                method,
                host: &host,
                path: &path,
                query,
                headers: extra,
                payload_sha256: &payload,
                amz_date: &date,
                region: &self.st.region,
                access_key: &self.st.access_key,
                secret_key: &self.st.secret_key,
            });
            let mut url = format!("{base}{}", sign::uri_encode(&path, true));
            if !query.is_empty() {
                url.push('?');
                url.push_str(&sign::canonical_query(query));
            }
            macro_rules! headers {
                ($b:expr) => {{
                    let mut b = $b.header("x-amz-date", &date).header("x-amz-content-sha256", &payload).header("authorization", &auth);
                    for (k, v) in extra {
                        b = b.header(k.as_str(), v.as_str());
                    }
                    b
                }};
            }
            let res = match method {
                "GET" => headers!(self.agent.get(&url)).call(),
                "HEAD" => headers!(self.agent.head(&url)).call(),
                "DELETE" => headers!(self.agent.delete(&url)).call(),
                "PUT" => headers!(self.agent.put(&url)).send(body),
                "POST" => headers!(self.agent.post(&url)).send(body),
                m => return Err(Err::op(format!("不支持的方法 {m}"))),
            };
            match res {
                Ok(r) => {
                    let status = r.status().as_u16();
                    let etag = r.headers().get("etag").and_then(|v| v.to_str().ok()).map(|s| s.trim_matches('"').to_string());
                    let length = r.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|s| s.parse().ok());
                    let resp = Resp { status, etag, length, body: r.into_body() };
                    if status >= 500 {
                        last = Err::op(format!("HTTP {status}"));
                        continue;
                    }
                    return Ok(resp);
                }
                Result::Err(e) => last = Err::net(format!("网络错误: {e}")),
            }
        }
        Result::Err(last)
    }

    /// 状态码不是 2xx 时把响应里的 Code/Message 变成错误
    fn ensure(&self, mut r: Resp, what: &str) -> Result<Resp, Err> {
        if (200..300).contains(&r.status) {
            return Ok(r);
        }
        let text = r.body.read_to_string().unwrap_or_default();
        let code = tag(&text, "Code").unwrap_or_default();
        let msg = tag(&text, "Message").unwrap_or_default();
        let detail = if code.is_empty() { format!("HTTP {}", r.status) } else { format!("{code}: {msg}") };
        let exit = if matches!(r.status, 401 | 403) || code.contains("SignatureDoesNotMatch") || code.contains("InvalidAccessKeyId") { 3 } else { 4 };
        Result::Err(Err { code: exit, msg: format!("{what}失败({detail})") })
    }

    /// 对象大小;不存在返回 None
    pub fn head(&self, key: &str) -> Result<Option<u64>, Err> {
        let full = self.full_key(key)?;
        let r = self.call("HEAD", &full, &[], &[], &[])?;
        if r.status == 404 {
            return Ok(None);
        }
        let r = self.ensure(r, "查询对象")?;
        Ok(Some(r.length.unwrap_or(0)))
    }

    pub fn put_small(&self, key: &str, data: &[u8]) -> Result<(), Err> {
        let full = self.full_key(key)?;
        let r = self.call("PUT", &full, &[], &[], data)?;
        self.ensure(r, "上传")?;
        Ok(())
    }

    /// 上传本地文件;≤ 一个分片大小走单次 PUT,否则分片。返回字节数。
    pub fn upload(&self, key: &str, file: &std::path::Path) -> Result<u64, Err> {
        let full = self.full_key(key)?;
        let mut f = std::fs::File::open(file).map_err(|e| Err::op(format!("打不开 {}: {e}", file.display())))?;
        let size = f.metadata().map_err(|e| Err::op(e.to_string()))?.len();
        if size <= PART_MIN {
            let mut buf = Vec::with_capacity(size as usize);
            f.read_to_end(&mut buf).map_err(|e| Err::op(format!("读文件失败: {e}")))?;
            let r = self.call("PUT", &full, &[], &[], &buf)?;
            self.ensure(r, "上传")?;
        } else {
            self.multipart(&full, &mut f, size)?;
        }
        match self.head(key)? {
            Some(n) if n == size => Ok(size),
            Some(n) => Result::Err(Err::op(format!("上传后大小不一致:本地 {size},远端 {n}"))),
            None => Result::Err(Err::op("上传后远端找不到对象")),
        }
    }

    fn multipart(&self, full: &str, f: &mut std::fs::File, size: u64) -> Result<(), Err> {
        let part = PART_MIN.max(size.div_ceil(MAX_PARTS));
        let q = [("uploads".to_string(), String::new())];
        let r = self.call("POST", full, &q, &[], &[])?;
        let mut r = self.ensure(r, "开始分片上传")?;
        let text = r.body.read_to_string().unwrap_or_default();
        let uid = tag(&text, "UploadId").ok_or_else(|| Err::op("响应里没有 UploadId"))?;
        let res = (|| -> Result<(), Err> {
            let mut etags = Vec::new();
            let mut buf = vec![0u8; part as usize];
            let mut n = 1;
            loop {
                let got = read_full(f, &mut buf).map_err(|e| Err::op(format!("读文件失败: {e}")))?;
                if got == 0 {
                    break;
                }
                let q = [("partNumber".to_string(), n.to_string()), ("uploadId".to_string(), uid.clone())];
                let r = self.call("PUT", full, &q, &[], &buf[..got])?;
                let r = self.ensure(r, &format!("上传第 {n} 片"))?;
                etags.push(r.etag.ok_or_else(|| Err::op("分片响应没有 ETag"))?);
                n += 1;
            }
            let mut xml = String::from("<CompleteMultipartUpload>");
            for (i, e) in etags.iter().enumerate() {
                xml.push_str(&format!("<Part><PartNumber>{}</PartNumber><ETag>\"{e}\"</ETag></Part>", i + 1));
            }
            xml.push_str("</CompleteMultipartUpload>");
            let q = [("uploadId".to_string(), uid.clone())];
            let r = self.call("POST", full, &q, &[], xml.as_bytes())?;
            let mut r = self.ensure(r, "合并分片")?;
            // 合并可能返回 200 但内容是错误
            let t = r.body.read_to_string().unwrap_or_default();
            if t.contains("<Error>") {
                return Result::Err(Err::op(format!("合并分片失败({}: {})", tag(&t, "Code").unwrap_or_default(), tag(&t, "Message").unwrap_or_default())));
            }
            Ok(())
        })();
        if res.is_err() {
            let q = [("uploadId".to_string(), uid)];
            let _ = self.call("DELETE", full, &q, &[], &[]);
        }
        res
    }

    /// 下载到 `dest`:先写 `dest.part`,大小对得上才改名
    pub fn download(&self, key: &str, dest: &std::path::Path) -> Result<u64, Err> {
        let full = self.full_key(key)?;
        let r = self.call("GET", &full, &[], &[], &[])?;
        if r.status == 404 {
            return Result::Err(Err::op("远端没有这个对象"));
        }
        let r = self.ensure(r, "下载")?;
        let expect = r.length;
        let part = std::path::PathBuf::from(format!("{}.part", dest.display()));
        let mut out = std::fs::File::create(&part).map_err(|e| Err::op(format!("建不了 {}: {e}", part.display())))?;
        let n = std::io::copy(&mut r.body.into_reader(), &mut out).map_err(|e| {
            let _ = std::fs::remove_file(&part);
            Err::net(format!("下载中断: {e}"))
        })?;
        out.flush().ok();
        drop(out);
        if expect.is_some_and(|e| e != n) {
            let _ = std::fs::remove_file(&part);
            return Result::Err(Err::op(format!("下载大小不一致:应为 {},实际 {n}", expect.unwrap_or(0))));
        }
        std::fs::rename(&part, dest).map_err(|e| Err::op(format!("改名失败: {e}")))?;
        Ok(n)
    }

    pub fn delete(&self, key: &str) -> Result<(), Err> {
        let full = self.full_key(key)?;
        let r = self.call("DELETE", &full, &[], &[], &[])?;
        // 删不存在的对象 S3 返回 204,个别实现返回 404,都算成功
        if r.status == 404 {
            return Ok(());
        }
        self.ensure(r, "删除")?;
        Ok(())
    }

    /// 列出相对前缀 `prefix` 下的所有对象(自动翻页)
    /// 列出账号下的桶(服务级 GET /)
    pub fn list_buckets(&self) -> Result<Vec<String>, Err> {
        let r = self.call("GET", "", &[], &[], &[])?;
        let mut r = self.ensure(r, "列出存储桶")?;
        let text = r.body.read_to_string().map_err(|e| Err::net(format!("读响应失败: {e}")))?;
        Ok(parse_buckets(&text))
    }

    /// 测连通和权限:列出、写一个小对象、读大小、删除
    pub fn check(&self) -> Result<(), Err> {
        self.list_dir("", 1)?;
        let key = format!(".otter-check-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
        let body = b"otter-helper check";
        self.put_small(&key, body)?;
        let got = self.head(&key)?;
        self.delete(&key)?;
        if got != Some(body.len() as u64) {
            return Err(Err::op("写入后读回的大小不对"));
        }
        Ok(())
    }

    /// 浏览用:列出相对前缀 `prefix`(空或以 `/` 结尾)下的一层:(子目录名带结尾 `/`,对象),最多翻 `max_pages` 页
    pub fn list_dir(&self, prefix: &str, max_pages: usize) -> Result<(Vec<String>, Vec<Object>), Err> {
        let base = if self.st.prefix.is_empty() { String::new() } else { format!("{}/", self.st.prefix) };
        let full_prefix = format!("{base}{}", prefix.trim_start_matches('/'));
        let (mut dirs, mut objs) = (Vec::new(), Vec::new());
        let mut token = String::new();
        for _ in 0..max_pages.max(1) {
            let mut q = vec![("delimiter".to_string(), "/".to_string()), ("list-type".to_string(), "2".to_string()), ("prefix".to_string(), full_prefix.clone())];
            if !token.is_empty() {
                q.push(("continuation-token".to_string(), token.clone()));
            }
            let r = self.call("GET", "", &q, &[], &[])?;
            let mut r = self.ensure(r, "列出对象")?;
            let text = r.body.read_to_string().map_err(|e| Err::net(format!("读响应失败: {e}")))?;
            dirs.extend(parse_prefixes(&text).into_iter().map(|p| self.strip_prefix(&p).to_string()));
            objs.extend(parse_list(&text).into_iter().map(|mut o| {
                o.key = self.strip_prefix(&o.key).to_string();
                o
            }));
            token = if tag(&text, "IsTruncated").as_deref() == Some("true") { tag(&text, "NextContinuationToken").unwrap_or_default() } else { String::new() };
            if token.is_empty() {
                break;
            }
        }
        // 目录占位对象(键以 / 结尾)不当文件显示
        objs.retain(|o| !o.key.ends_with('/') && o.key != prefix);
        Ok((dirs, objs))
    }

    pub fn list(&self, prefix: &str) -> Result<Vec<Object>, Err> {
        let base = if self.st.prefix.is_empty() { String::new() } else { format!("{}/", self.st.prefix) };
        let full_prefix = format!("{base}{}", prefix.trim_start_matches('/'));
        let mut out = Vec::new();
        let mut token = String::new();
        loop {
            let mut q = vec![("list-type".to_string(), "2".to_string()), ("prefix".to_string(), full_prefix.clone())];
            if !token.is_empty() {
                q.push(("continuation-token".to_string(), token.clone()));
            }
            let r = self.call("GET", "", &q, &[], &[])?;
            let mut r = self.ensure(r, "列出对象")?;
            let text = r.body.read_to_string().map_err(|e| Err::net(format!("读响应失败: {e}")))?;
            out.extend(parse_list(&text).into_iter().map(|mut o| {
                o.key = self.strip_prefix(&o.key).to_string();
                o
            }));
            if tag(&text, "IsTruncated").as_deref() == Some("true") {
                token = tag(&text, "NextContinuationToken").unwrap_or_default();
                if token.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(out)
    }
}

fn read_full(f: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

pub fn unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// 取第一个 `<name>…</name>` 的内容(已还原转义)
pub fn tag(xml: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let i = xml.find(&open)? + open.len();
    let j = xml[i..].find(&format!("</{name}>"))? + i;
    Some(unescape(&xml[i..j]))
}

/// `<CommonPrefixes><Prefix>…</Prefix></CommonPrefixes>` 里的前缀
pub fn parse_prefixes(xml: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<CommonPrefixes>") {
        let Some(j) = rest[i..].find("</CommonPrefixes>") else { break };
        if let Some(p) = tag(&rest[i..i + j], "Prefix") {
            v.push(p);
        }
        rest = &rest[i + j..];
    }
    v
}

pub fn parse_buckets(xml: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<Bucket>") {
        let Some(j) = rest[i..].find("</Bucket>") else { break };
        if let Some(n) = tag(&rest[i..i + j], "Name") {
            v.push(n);
        }
        rest = &rest[i + j..];
    }
    v
}

pub fn parse_list(xml: &str) -> Vec<Object> {
    let mut v = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find("<Contents>") {
        let Some(j) = rest[i..].find("</Contents>") else { break };
        let block = &rest[i..i + j];
        if let Some(key) = tag(block, "Key") {
            v.push(Object { key, size: tag(block, "Size").and_then(|s| s.parse().ok()).unwrap_or(0), modified: tag(block, "LastModified").unwrap_or_default() });
        }
        rest = &rest[i + j..];
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(prefix: &str, path_style: bool) -> Client {
        Client::new(Store {
            endpoint: "https://oss-cn-hangzhou.aliyuncs.com".into(),
            region: "oss-cn-hangzhou".into(),
            bucket: "bk".into(),
            prefix: prefix.into(),
            access_key: "a".into(),
            secret_key: "s".into(),
            path_style,
        })
    }

    #[test]
    fn builds_keys_and_targets() {
        let c = client("otter/db", false);
        assert_eq!(c.full_key("pg/a.dump").unwrap(), "otter/db/pg/a.dump");
        assert!(c.full_key("../x").is_err() && c.full_key("a//b").is_err() && c.full_key("").is_err());
        assert_eq!(c.target("otter/db/x").1, "bk.oss-cn-hangzhou.aliyuncs.com");
        assert_eq!(c.target("otter/db/x").2, "/otter/db/x");
        let p = client("", true);
        assert_eq!(p.full_key("a").unwrap(), "a");
        assert_eq!(p.target("a/b").2, "/bk/a/b");
        assert_eq!(p.target("").2, "/bk/");
        assert_eq!(p.target("").1, "oss-cn-hangzhou.aliyuncs.com");
    }

    #[test]
    fn strips_store_prefix() {
        let c = client("otter/db", false);
        assert_eq!(c.strip_prefix("otter/db/pg/a.dump"), "pg/a.dump");
        assert_eq!(client("", false).strip_prefix("x/y"), "x/y");
    }

    #[test]
    fn parses_list_xml() {
        let x = "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>t&amp;1</NextContinuationToken>\
                 <Contents><Key>a/b&amp;c.gz</Key><LastModified>2026-11-28T01:00:00.000Z</LastModified><Size>12</Size></Contents>\
                 <Contents><Key>a/d</Key><LastModified>2026-11-28T02:00:00.000Z</LastModified><Size>0</Size></Contents></ListBucketResult>";
        let v = parse_list(x);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].key.as_str(), v[0].size), ("a/b&c.gz", 12));
        assert_eq!(v[1].modified, "2026-11-28T02:00:00.000Z");
        assert_eq!(tag(x, "NextContinuationToken").unwrap(), "t&1");
        assert_eq!(tag(x, "IsTruncated").unwrap(), "true");
    }

    #[test]
    fn parses_common_prefixes() {
        let x = "<R><Prefix>a/</Prefix><CommonPrefixes><Prefix>a/db/</Prefix></CommonPrefixes><CommonPrefixes><Prefix>a/web/</Prefix></CommonPrefixes></R>";
        assert_eq!(parse_prefixes(x), vec!["a/db/", "a/web/"]);
    }

    #[test]
    fn parses_bucket_list() {
        let x = "<ListAllMyBucketsResult><Buckets><Bucket><Name>a-1</Name><CreationDate>x</CreationDate></Bucket><Bucket><Name>b&amp;2</Name></Bucket></Buckets></ListAllMyBucketsResult>";
        assert_eq!(parse_buckets(x), vec!["a-1", "b&2"]);
        assert!(parse_buckets("<Error/>").is_empty());
    }

    #[test]
    fn service_target_has_no_bucket() {
        let mut c = client("", false);
        c.st.bucket.clear();
        assert_eq!(c.target(""), ("https://oss-cn-hangzhou.aliyuncs.com".to_string(), "oss-cn-hangzhou.aliyuncs.com".to_string(), "/".to_string()));
    }

    #[test]
    fn parses_error_xml() {
        let x = "<Error><Code>NoSuchBucket</Code><Message>The specified bucket does not exist</Message></Error>";
        assert_eq!(tag(x, "Code").unwrap(), "NoSuchBucket");
        assert!(tag(x, "Nope").is_none());
    }
}
