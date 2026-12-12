//! 服务器端数据目录 `/opt/otter/`:路径常量、初始化脚本、命名规则和几个脚本小零件。
//! 目录表、原则见 `docs/modules/srvdata.md`、决策 0012。**所有功能不得自己拼 `/opt/otter/...` 路径,一律从这里取。**

use crate::sysops::quote;

/// 数据目录根
pub const ROOT: &str = "/opt/otter";
/// 布局版本(`otter.json` 里的 `layout`)。服务器上的比这个大,只读不改
pub const LAYOUT: u32 = 1;
pub const WEB: &str = "/opt/otter/websites";
pub const DB: &str = "/opt/otter/databases";
/// 单机「应用（App）」目录：每个应用一个 `<app-id>/` 子目录（含 app.json、compose.yml、revisions/、secrets/）
pub const APPS: &str = "/opt/otter/apps";
/// Otter 共享边缘网络名：otter-openresty 与对外暴露域名的应用服务接入此网络，通过 Docker 内置 DNS 一跳直达多副本
pub const EDGE_NET: &str = "otter-edge";
/// `otter-edge` 对应的固定宿主机网桥网卡名，方便防火墙稳定放行容器到宿主机的 `host.docker.internal` 入站流量
pub const EDGE_BRIDGE: &str = "otter-edge0";
/// Otter 共享 IPv6 双栈出网网络名：勾选「启用 IPv6」的应用服务额外接入此网络即可在容器内发起 IPv6 出向请求
pub const IPV6_NET: &str = "otter-ipv6";
/// `otter-ipv6` 对应的固定宿主机网桥网卡名
pub const IPV6_BRIDGE: &str = "otter-ipv60";

/// 确保 `otter-edge` 网络已存在（新建时绑定固定网桥名 `otter-edge0`）
pub fn ensure_edge_net_script() -> String {
    format!(
        "docker network inspect '{EDGE_NET}' >/dev/null 2>&1 || docker network create -o com.docker.network.bridge.name='{EDGE_BRIDGE}' '{EDGE_NET}' >/dev/null"
    )
}

/// 确保 `otter-ipv6` 双栈网络已存在并保障 NAT66 转发（兼容 Docker 27+ 原生 ip6tables 与旧版 Docker）
pub fn ensure_ipv6_net_script() -> String {
    format!(
        r#"if ! docker network inspect '{IPV6_NET}' >/dev/null 2>&1; then
  docker network create --ipv6 --subnet='fd00:0:0:6::/64' -o com.docker.network.bridge.name='{IPV6_BRIDGE}' '{IPV6_NET}' >/dev/null 2>&1 \
    || docker network create --ipv6 --subnet='fd00:10:6::/64' -o com.docker.network.bridge.name='{IPV6_BRIDGE}' '{IPV6_NET}' >/dev/null
fi
sysctl -w net.ipv6.conf.all.forwarding=1 >/dev/null 2>&1 || true
_v6sub=$(docker network inspect -f '{{{{range .IPAM.Config}}}}{{{{if .Subnet}}}}{{{{.Subnet}}}}{{{{"\n"}}}}{{{{end}}}}{{{{end}}}}' '{IPV6_NET}' 2>/dev/null | grep ':' | head -n 1 || true)
if [ -n "$_v6sub" ] && command -v ip6tables >/dev/null 2>&1; then
  ip6tables -t nat -C POSTROUTING -s "$_v6sub" ! -o '{IPV6_BRIDGE}' -j MASQUERADE 2>/dev/null \
    || ip6tables -t nat -A POSTROUTING -s "$_v6sub" ! -o '{IPV6_BRIDGE}' -j MASQUERADE 2>/dev/null || true
  ip6tables -C FORWARD -i '{IPV6_BRIDGE}' -j ACCEPT 2>/dev/null \
    || ip6tables -I FORWARD 1 -i '{IPV6_BRIDGE}' -j ACCEPT 2>/dev/null || true
  ip6tables -C FORWARD -o '{IPV6_BRIDGE}' -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT 2>/dev/null \
    || ip6tables -I FORWARD 1 -o '{IPV6_BRIDGE}' -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT 2>/dev/null || true
fi"#
    )
}
pub const JOBS: &str = "/opt/otter/jobs";
pub const TMP: &str = "/opt/otter/tmp";
pub const LOCK: &str = "/opt/otter/.lock";
/// otter-helper 所在目录(决策 0016):只放 App 推送的那个二进制
pub const BIN: &str = "/opt/otter/bin";
/// 扫描外部证书:变量 `$c` 是证书 PEM,输出 App 能解析的几行(到期、颁发者、SAN)。
/// 优先用 helper 的 `cert dump`(不依赖 openssl,决策 0020),没有或旧版本时退回 openssl
pub fn ext_cert_dump() -> String {
    format!(
        r#"d=; [ -x {h} ] && d=$(printf '%s\n' "$c" | {h} cert dump 2>/dev/null); if [ -n "$d" ]; then printf '%s\n' "$d"; else echo "$c" | openssl x509 -noout -enddate -issuer -subject -ext subjectAltName 2>/dev/null || echo "$c" | openssl x509 -noout -enddate -issuer -subject 2>/dev/null || true; fi"#,
        h = HELPER
    )
}

pub const HELPER: &str = "/opt/otter/bin/otter-helper";
/// 备份存储的凭据目录(root 0700),每个存储一个 `storage-<编号>.env`(0600)
pub const SECRETS: &str = "/opt/otter/secrets";

pub fn storage_env(id: &str) -> String {
    format!("{SECRETS}/storage-{id}.env")
}

/// 所有 compose 文件的统一位置:`docker/compose/<名>/`
pub const COMPOSE: &str = "/opt/otter/docker/compose";
/// 容器自动更新配置(root 0640,纳入 otter-helper state 白名单 `docker.update`)
pub const DOCKER_UPDATE_JSON: &str = "/opt/otter/docker/update.json";
/// 容器远端镜像检查结果缓存(root 0640,按容器名逐条存储)
pub const DOCKER_CHECK_CACHE: &str = "/opt/otter/docker/check-cache.json";
/// 容器自动更新防重入锁(flock -n,避免 1 分钟短间隔并发执行)
pub const DOCKER_UPDATE_LOCK: &str = "/opt/otter/docker/.update.lock";
/// 容器自动更新的统一 cron 文件
pub const DOCKER_UPDATE_CRON: &str = "/etc/cron.d/otter-docker-update";

pub fn compose_dir(name: &str) -> String {
    format!("{COMPOSE}/{name}")
}

/// 名字(账号 id、证书名、站点名)只允许 `[a-z0-9._-]`,不以 `.`、`-` 开头,最长 64
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.starts_with(['.', '-']) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

/// 名字显示给人看:`_wildcard_` 还原成 `*`(磁盘上的名字不变)
pub fn display_name(n: &str) -> String {
    n.replace("_wildcard_", "*")
}

/// 域名变成名字:转小写,`*` 写成 `_wildcard_`,其余不合规的字符换成 `-`
pub fn name_of_domain(d: &str) -> String {
    let d = d.trim().to_lowercase().replace('*', "_wildcard_");
    let s: String = d.chars().map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    s.trim_start_matches(['.', '-']).chars().take(64).collect()
}

/// 初始化脚本(要 root,可重复执行):建目录、设权限、没有 `otter.json` 就写一个
pub fn init_script() -> String {
    format!(
        "set -e; mkdir -p {r}/docker/compose {r}/jobs {r}/tmp {r}/bin {r}/secrets {w}/conf/conf.d {w}/conf/backup {w}/sites {w}/acme-webroot {w}/certs {w}/accounts {w}/secrets/acme {w}/secrets/dns {w}/bin {w}/logs; \
         chmod 755 {r} {w}; chmod 700 {w}/secrets {r}/secrets; chmod 750 {w}/accounts {w}/certs; \
         [ -f {r}/otter.json ] || printf '{{\"layout\":{l},\"created\":\"%s\",\"by\":\"otter\"}}\\n' \"$(date -u +%Y-%m-%dT%H:%M:%SZ)\" > {r}/otter.json",
        r = ROOT,
        w = WEB,
        l = LAYOUT
    )
}

/// 要收紧的索引目录(0750 root):账号索引、证书(含 meta)、防火墙配置。`conf/` 和 `conf.d/` 不收紧——
/// 容器里非 root 的 nginx 工作进程要读里面的 htpasswd,目录得保持可穿过;里面的站点配置文件改成 0640
pub const TIGHT_DIRS: &[&str] = &["/opt/otter/websites/accounts", "/opt/otter/websites/certs", "/opt/otter/firewall"];

/// 体检脚本片段:找出权限过宽的索引文件和目录,每个输出一行 `index <路径>`
pub fn index_perm_check() -> String {
    let dirs = TIGHT_DIRS.join(" ");
    format!(
        "for d in {dirs}; do [ -d $d ] && find $d -maxdepth 0 -perm /007 2>/dev/null | sed 's/^/index /'; done\n\
         find {w}/accounts {w}/target.env {w}/conf/nginx.conf -type f -perm /004 2>/dev/null | sed 's/^/index /'\n\
         find {w}/certs -name meta.json -perm /004 2>/dev/null | sed 's/^/index /'\n\
         find {w}/conf/conf.d -type f -name '*.conf*' -perm /004 2>/dev/null | head -n 50 | sed 's/^/index /'",
        w = WEB
    )
}

/// 修复索引权限的脚本片段(幂等):目录 0750,索引和配置文件 0640。htpasswd 等 nginx 工作进程要读的文件不动
pub fn fix_index_perms() -> String {
    let dirs = TIGHT_DIRS.join(" ");
    format!(
        "for d in {dirs}; do [ -d $d ] && chmod 750 $d; done; find {w}/accounts -type f -exec chmod 640 {{}} + 2>/dev/null; chmod 640 {w}/target.env {w}/conf/nginx.conf 2>/dev/null; find {w}/certs -name meta.json -exec chmod 640 {{}} + 2>/dev/null; find {w}/conf/conf.d -type f -name '*.conf*' -exec chmod 640 {{}} + 2>/dev/null; ",
        w = WEB
    )
}

/// 多步操作的开头:拿 `.lock` 上的锁(最多等 30 秒);没有 `flock` 就跳过。拿不到输出 `ERR:…` 并退出
pub fn lock_prelude() -> String {
    format!("mkdir -p {ROOT}; exec 9>{LOCK}; if command -v flock >/dev/null 2>&1; then flock -w 30 9 || {{ echo 'ERR:另一个操作正在进行,请稍后再试'; exit 0; }}; fi")
}

/// 同 [`lock_prelude`],但拿不到锁按失败退出(给按退出码判断成败的普通任务用)
pub fn lock_or_fail() -> String {
    format!("mkdir -p {ROOT}; exec 9>{LOCK}; if command -v flock >/dev/null 2>&1; then flock -w 30 9 || {{ echo '另一个操作正在进行,请稍后再试' >&2; exit 1; }}; fi")
}

/// 脚本片段:用 helper 的 `state read` 读多个种类到变量 `ST`(JSON 一行)。helper 不在、版本太旧(没有 `state`)、
/// 读失败都让 `ST` 为空,调用方据此退回旧的 shell 读法。`cond` 是额外的 shell 条件(如 `[ "$CONF" = ... ]`),不满足也不用 helper
pub fn state_read_snippet(kinds: &[&str], cond: &str) -> String {
    format!("ST=; if {cond} && [ -x {HELPER} ]; then ST=$({HELPER} state read {} 2>/dev/null | head -n1); case \"$ST\" in '{{\"api\":'*) ;; *) ST= ;; esac; fi", kinds.join(" "))
}

/// `state read` 输出里的一个文件
#[derive(Clone, Debug, PartialEq)]
pub struct StateFile {
    /// 相对 `/opt/otter` 的路径(cron 是绝对路径)
    pub path: String,
    pub sha256: String,
    pub text: String,
    pub truncated: bool,
}

/// `state read` 的输出
#[derive(Clone, Debug, PartialEq)]
pub struct StateDoc(pub serde_json::Value);

impl StateDoc {
    pub fn parse(s: &str) -> Option<StateDoc> {
        let v: serde_json::Value = serde_json::from_str(s.trim()).ok()?;
        v.get("api")?.as_u64().filter(|a| *a >= 4)?;
        Some(StateDoc(v))
    }
    /// helper 自己统计的 `state read` 耗时(微秒);包含读文件、算哈希、解析证书,不含进程启动和 SSH
    pub fn elapsed_us(&self) -> Option<u64> {
        self.0.get("elapsed_us")?.as_u64()
    }
    /// 写一行日志:谁读的、读了几个文件、helper 内部耗时(排查慢的时候看)
    pub fn log(&self, who: &str) {
        let n: usize = self.0.get("items").and_then(|i| i.as_object()).map(|m| m.keys().map(|k| self.files(k).len()).sum()).unwrap_or(0);
        crate::logs::push(crate::logs::Level::Debug, "helper", format!("state read({who}):{n} 个文件,helper 内部 {} µs", self.elapsed_us().map(|u| u.to_string()).unwrap_or_else(|| "?".into())));
    }
    pub fn item(&self, kind: &str) -> Option<&serde_json::Value> {
        self.0.get("items")?.get(kind)
    }
    pub fn files(&self, kind: &str) -> Vec<StateFile> {
        let Some(a) = self.item(kind).and_then(|i| i.get("files")).and_then(|f| f.as_array()) else { return vec![] };
        a.iter()
            .filter_map(|f| {
                Some(StateFile {
                    path: f.get("path")?.as_str()?.to_string(),
                    sha256: f.get("sha256")?.as_str()?.to_string(),
                    text: f.get("text")?.as_str()?.to_string(),
                    truncated: f.get("truncated").and_then(|t| t.as_bool()).unwrap_or(false),
                })
            })
            .collect()
    }
    /// 名字以 `prefix` 开头的种类里的所有文件(带参数的种类如 `databases.dests:<容器>`)
    pub fn files_with_prefix(&self, prefix: &str) -> Vec<StateFile> {
        let Some(m) = self.0.get("items").and_then(|i| i.as_object()) else { return vec![] };
        m.keys().filter(|k| k.starts_with(prefix)).flat_map(|k| self.files(k)).collect()
    }
    /// 种类的 `certs` 数组
    pub fn certs(&self, kind: &str) -> Vec<serde_json::Value> {
        self.item(kind).and_then(|i| i.get("certs")).and_then(|c| c.as_array()).cloned().unwrap_or_default()
    }
    /// 某个种类整体读失败的原因
    pub fn err(&self, kind: &str) -> Option<String> {
        self.item(kind)?.get("err")?.as_str().map(str::to_string)
    }
}

/// 写前校验(乐观并发,决策 0002/0019):在脚本拿到锁之后(第一行是 `lock_prelude`)插入,文件现在的 sha256 和读到时不同就输出
/// `ERR:CONFLICT:<路径>` 并退出。`guards` 是(路径, 读到时的哈希或 `none`);空则原样返回
pub fn with_guards(script: String, guards: &[(String, String)]) -> String {
    with_guards_as(script, guards, false)
}

/// 同 [`with_guards`];`plain` 为真时冲突写到 stderr 并以 1 退出(给按退出码判断成败的普通任务用)
pub fn with_guards_as(script: String, guards: &[(String, String)], plain: bool) -> String {
    if guards.is_empty() {
        return script;
    }
    // 优先用 helper 的 `state hash`(和读文件时同一口径,白名单内);没有、旧版本或白名单外就退回 sha256sum / shasum
    let mut g = format!("sha() {{ c=; [ -x {h} ] && c=$({h} state hash \"$1\" 2>/dev/null); [ -n \"$c\" ] || c=$(sha256sum \"$1\" 2>/dev/null | cut -d' ' -f1); [ -n \"$c\" ] || c=$(shasum -a 256 \"$1\" 2>/dev/null | cut -d' ' -f1); [ -n \"$c\" ] || c=none; echo $c; }}\n", h = HELPER);
    for (p, h) in guards {
        let name = p.rsplit('/').next().unwrap_or(p);
        let fail = if plain { format!("echo '{name} 已被他人修改,请刷新后再试' >&2; exit 1") } else { format!("echo 'ERR:CONFLICT:{name}'; exit 0") };
        g += &format!("[ \"$(sha {})\" = {} ] || {{ {fail}; }}\n", quote(p), quote(h));
    }
    match script.split_once('\n') {
        Some((first, rest)) if first.contains("flock") => format!("{first}\n{g}{rest}"),
        _ => format!("{g}{script}"),
    }
}

/// 把一段文本写到服务器上的路径(原子:先写同目录临时文件再 `mv`),内容用 base64 带进脚本,免去转义
pub fn write_file_cmd(path: &str, content: &str, mode: &str) -> String {
    let q = quote(path);
    format!("printf %s {} | base64 -d > {q}.tmp && chmod {mode} {q}.tmp && mv {q}.tmp {q}", quote(&b64(content.as_bytes())))
}

/// 标准 base64(带 `=` 补位)
pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for ch in data.chunks(3) {
        let n = (ch[0] as u32) << 16 | (*ch.get(1).unwrap_or(&0) as u32) << 8 | *ch.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if ch.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if ch.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// 标准 base64 解码,忽略空白(`base64` 命令会按 76 列换行);非法字符返回 None
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut acc, mut bits) = (0u32, 0u32);
    for ch in s.bytes() {
        let v = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// 读 `otter.json` 里的布局版本
pub fn parse_layout(text: &str) -> Option<u32> {
    serde_json::from_str::<serde_json::Value>(text.trim()).ok()?.get("layout")?.as_u64().map(|v| v as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_validated_and_derived() {
        assert!(valid_name("a.com") && valid_name("my-site_1") && valid_name("_wildcard_.a.com"));
        assert!(!valid_name("") && !valid_name("../x") && !valid_name("-x") && !valid_name(".x") && !valid_name("A.com") && !valid_name("a b") && !valid_name("a/b"));
        assert_eq!(name_of_domain("*.Example.com"), "_wildcard_.example.com");
        assert_eq!(display_name("_wildcard_.s.a.cn"), "*.s.a.cn");
        assert_eq!(name_of_domain(" a b.com"), "a-b.com");
        assert!(valid_name(&name_of_domain("*.a.com")));
    }

    #[test]
    fn base64_matches_known_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64("你好\n".as_bytes()), "5L2g5aW9Cg==");
    }

    #[test]
    fn base64_roundtrips() {
        for d in [&b""[..], b"f", b"fo", b"foo", "你好\n".as_bytes(), &[0u8, 255, 128, 7]] {
            assert_eq!(b64_decode(&b64(d)).unwrap(), d);
        }
        assert_eq!(b64_decode("Zm9v\nYmFy\n").unwrap(), b"foobar");
        assert!(b64_decode("a*b").is_none());
    }

    #[test]
    fn layout_is_read() {
        assert_eq!(parse_layout(r#"{"layout":1,"by":"otter"}"#), Some(1));
        assert_eq!(parse_layout("x"), None);
    }

    #[test]
    fn init_script_is_valid_shell_and_idempotent() {
        let d = std::env::temp_dir().join(format!("otter-srvdata-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let s = init_script().replace(ROOT, d.to_str().unwrap());
        for _ in 0..2 {
            let o = std::process::Command::new("sh").arg("-c").arg(&s).output().unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
        assert!(d.join("websites/conf/conf.d").is_dir() && d.join("websites/secrets/dns").is_dir() && d.join("docker/compose").is_dir());
        assert_eq!(parse_layout(&std::fs::read_to_string(d.join("otter.json")).unwrap()), Some(1));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(d.join("websites/secrets")).unwrap().permissions().mode() & 0o777, 0o700);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_file_roundtrips_any_content() {
        let d = std::env::temp_dir().join(format!("otter-wf-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("it's a file");
        let text = "line1\n'quoted' \"x\" $HOME `id`\n中文\n";
        let o = std::process::Command::new("sh").arg("-c").arg(write_file_cmd(p.to_str().unwrap(), text, "600")).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), text);
        let _ = std::fs::remove_dir_all(&d);
    }
}
