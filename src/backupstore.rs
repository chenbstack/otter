//! 备份存储(S3 兼容对象存储)的服务器端脚本零件:部署 otter-helper、写凭据文件、检测、上传、清理。
//! 设计见 `docs/modules/backupstore.md`、决策 0016。密钥只经 stdin 传到服务器,不进命令行和脚本文本。

use crate::srvdata::{self, HELPER};
use crate::store::BackupStoreRow;
use crate::sysops::quote;

/// 对象存储厂商:选了厂商后区域是下拉、endpoint 自动生成(决策 0016 只用 S3 兼容端点)
pub struct Provider {
    pub key: &'static str,
    pub name: &'static str,
    /// (区域编号, 显示名);空表示手填(自定义)
    pub regions: &'static [(&'static str, &'static str)],
    /// endpoint 模板,`{region}`、`{account}` 会被替换;空表示手填
    pub endpoint: &'static str,
    pub path_style: bool,
    /// 需要账号 ID(Cloudflare R2)
    pub account: bool,
    /// 给用户的一句提示
    pub hint: &'static str,
}

pub const PROVIDERS: &[Provider] = &[
    Provider {
        key: "aliyun",
        name: "阿里云 OSS",
        regions: &[
            ("cn-hangzhou", "华东1(杭州)"),
            ("cn-shanghai", "华东2(上海)"),
            ("cn-nanjing", "华东5(南京)"),
            ("cn-qingdao", "华北1(青岛)"),
            ("cn-beijing", "华北2(北京)"),
            ("cn-zhangjiakou", "华北3(张家口)"),
            ("cn-huhehaote", "华北5(呼和浩特)"),
            ("cn-wulanchabu", "华北6(乌兰察布)"),
            ("cn-shenzhen", "华南1(深圳)"),
            ("cn-heyuan", "华南2(河源)"),
            ("cn-guangzhou", "华南3(广州)"),
            ("cn-chengdu", "西南1(成都)"),
            ("cn-hongkong", "中国香港"),
            ("ap-southeast-1", "新加坡"),
            ("ap-southeast-5", "印尼(雅加达)"),
            ("ap-northeast-1", "日本(东京)"),
            ("us-west-1", "美国(硅谷)"),
            ("us-east-1", "美国(弗吉尼亚)"),
            ("eu-central-1", "德国(法兰克福)"),
            ("eu-west-1", "英国(伦敦)"),
        ],
        endpoint: "https://s3.oss-{region}.aliyuncs.com",
        path_style: false,
        account: false,
        hint: "密钥建议用 RAM 子账号,只授权这个 Bucket",
    },
    Provider {
        key: "tencent",
        name: "腾讯云 COS",
        regions: &[
            ("ap-beijing", "北京"),
            ("ap-shanghai", "上海"),
            ("ap-nanjing", "南京"),
            ("ap-guangzhou", "广州"),
            ("ap-chengdu", "成都"),
            ("ap-chongqing", "重庆"),
            ("ap-hongkong", "中国香港"),
            ("ap-singapore", "新加坡"),
            ("ap-tokyo", "东京"),
            ("ap-seoul", "首尔"),
            ("ap-bangkok", "曼谷"),
            ("ap-mumbai", "孟买"),
            ("na-siliconvalley", "硅谷"),
            ("na-ashburn", "弗吉尼亚"),
            ("na-toronto", "多伦多"),
            ("eu-frankfurt", "法兰克福"),
        ],
        endpoint: "https://cos.{region}.myqcloud.com",
        path_style: false,
        account: false,
        hint: "Bucket 名要带 APPID 后缀,例如 backup-1250000000",
    },
    Provider {
        key: "huawei",
        name: "华为云 OBS",
        regions: &[
            ("cn-north-4", "华北-北京四"),
            ("cn-north-1", "华北-北京一"),
            ("cn-east-3", "华东-上海一"),
            ("cn-east-2", "华东-上海二"),
            ("cn-south-1", "华南-广州"),
            ("cn-southwest-2", "西南-贵阳一"),
            ("ap-southeast-1", "中国-香港"),
            ("ap-southeast-2", "亚太-曼谷"),
            ("ap-southeast-3", "亚太-新加坡"),
        ],
        endpoint: "https://obs.{region}.myhuaweicloud.com",
        path_style: false,
        account: false,
        hint: "",
    },
    Provider {
        key: "cloudflare",
        name: "Cloudflare R2",
        regions: &[("auto", "自动")],
        endpoint: "https://{account}.r2.cloudflarestorage.com",
        path_style: true,
        account: true,
        hint: "账号 ID 在 Cloudflare 控制台 R2 页面右侧;密钥用 R2 的 API 令牌(S3 凭据)",
    },
    Provider {
        key: "aws",
        name: "AWS S3",
        regions: &[
            ("us-east-1", "美国东部(弗吉尼亚北部)"),
            ("us-east-2", "美国东部(俄亥俄)"),
            ("us-west-1", "美国西部(加利福尼亚北部)"),
            ("us-west-2", "美国西部(俄勒冈)"),
            ("ap-east-1", "香港"),
            ("ap-southeast-1", "新加坡"),
            ("ap-southeast-2", "悉尼"),
            ("ap-northeast-1", "东京"),
            ("ap-northeast-2", "首尔"),
            ("ap-south-1", "孟买"),
            ("eu-central-1", "法兰克福"),
            ("eu-west-1", "爱尔兰"),
            ("eu-west-2", "伦敦"),
            ("sa-east-1", "圣保罗"),
        ],
        endpoint: "https://s3.{region}.amazonaws.com",
        path_style: false,
        account: false,
        hint: "",
    },
    Provider { key: "custom", name: "自定义", regions: &[], endpoint: "", path_style: false, account: false, hint: "MinIO、七牛、Backblaze B2 等其它 S3 兼容服务,自己填 Endpoint 和区域" },
];

pub fn provider(key: &str) -> &'static Provider {
    PROVIDERS.iter().find(|p| p.key == key).unwrap_or(&PROVIDERS[PROVIDERS.len() - 1])
}

impl Provider {
    /// 自动生成的 endpoint;缺账号 ID(R2)返回空
    pub fn endpoint_for(&self, region: &str, account: &str) -> String {
        if self.endpoint.is_empty() || (self.account && account.is_empty()) {
            return String::new();
        }
        self.endpoint.replace("{region}", region).replace("{account}", account)
    }

    /// 从已保存的 endpoint 里取回账号 ID(R2)
    pub fn account_of(&self, endpoint: &str) -> String {
        if !self.account {
            return String::new();
        }
        endpoint.trim_start_matches("https://").split('.').next().unwrap_or("").to_string()
    }
}

/// 内嵌的 helper 版本(来自 helper/Cargo.toml)
pub const HELPER_VERSION: &str = env!("HELPER_VERSION");

static X86: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/helper-x86_64.gz"));
static ARM: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/helper-aarch64.gz"));

/// 内嵌的压缩二进制;这个架构没有(或构建时没带)返回 None
pub fn helper_gz(arch: &str) -> Option<&'static [u8]> {
    let b = match arch {
        "x86_64" | "amd64" => X86,
        "aarch64" | "arm64" => ARM,
        _ => return None,
    };
    (!b.is_empty()).then_some(b)
}

/// 凭据文件 `storage-<id>.env` 的内容(格式见 helper 的 config)
pub fn env_content(b: &BackupStoreRow, secret_key: &str) -> String {
    format!(
        "ENDPOINT={}\nREGION={}\nBUCKET={}\nPREFIX={}\nACCESS_KEY={}\nSECRET_KEY={}\nPATH_STYLE={}\n",
        b.endpoint,
        b.region,
        b.bucket,
        b.prefix,
        b.access_key,
        secret_key,
        if b.path_style { "1" } else { "0" }
    )
}

/// 探测:输出 `arch=<uname -m>` 和 `ver=<helper 版本,没装为空>`
pub fn probe_script() -> String {
    format!("echo \"arch=$(uname -m)\"; echo \"os=$(uname -s)\"; echo \"ver=$({HELPER} version 2>/dev/null | head -n1)\"")
}

/// 解析探测输出:(架构, 系统, helper 版本行)
pub fn parse_probe(out: &str) -> (String, String, String) {
    let g = |k: &str| out.lines().find_map(|l| l.strip_prefix(k)).unwrap_or("").trim().to_string();
    (g("arch="), g("os="), g("ver="))
}

/// 已装的版本是否就是内嵌的这一版(`otter-helper 0.1.0 api=1`)
pub fn version_ok(ver_line: &str) -> bool {
    ver_line.split_whitespace().nth(1) == Some(HELPER_VERSION)
}

/// 部署:stdin 是二进制 gzip 的 base64。原子替换,权限 root 755
pub fn deploy_script() -> String {
    format!("set -e; mkdir -p {bin}; base64 -d | gunzip > {h}.tmp; chmod 755 {h}.tmp; mv {h}.tmp {h}; {h} version", bin = srvdata::BIN, h = HELPER)
}

/// 写凭据并检测:stdin 是 env 内容。目录 700、文件 600;检测输出 `OK …` 或失败原因(最后一行)
pub fn write_env_script(id: i64, check: bool) -> String {
    let f = srvdata::storage_env(&id.to_string());
    let chk = if check { format!("; {HELPER} check --store {id}") } else { String::new() };
    format!("set -e; umask 077; mkdir -p {s}; chmod 700 {s}; cat > {f}.tmp; chmod 600 {f}.tmp; mv {f}.tmp {f}{chk}", s = srvdata::SECRETS, f = quote(&f))
}

/// 本机直连用的客户端(测试连接、列桶、浏览):不经服务器
pub fn local_client(b: &BackupStoreRow, secret: &str) -> otter_helper::s3::Client {
    otter_helper::s3::Client::new(otter_helper::config::Store {
        endpoint: b.endpoint.clone(),
        region: b.region.clone(),
        bucket: b.bucket.clone(),
        prefix: b.prefix.clone(),
        access_key: b.access_key.clone(),
        secret_key: secret.to_string(),
        path_style: b.path_style,
    })
}

/// 只检测(凭据已在服务器上)
pub fn check_script(id: i64) -> String {
    format!("{HELPER} check --store {id}")
}

/// 删除服务器上的凭据文件
pub fn remove_env_script(id: i64) -> String {
    format!("rm -f {}", quote(&srvdata::storage_env(&id.to_string())))
}

/// 一次上传/清理的去向:存储编号 + 数据库备份在存储里的目录 `base`(相对存储前缀)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remote {
    pub id: i64,
    /// `<服务器地址>/database/<数据库类型>/<容器名>`;文件在其下的 `<库名>/<文件名>`
    pub base: String,
}

/// 服务器地址做成一级目录名:只留字母数字和 `.-_`,别的(IPv6 的冒号等)换成 `_`
pub fn host_dir(host: &str) -> Result<String, String> {
    let h: String = host.trim().chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' }).collect();
    if h.is_empty() || h.chars().all(|c| c == '.') {
        return Err("服务器地址不能作目录名".into());
    }
    Ok(h)
}

impl Remote {
    /// `<地址>/database/<类型>/<容器>`;远端键 = 存储前缀 + base + `/<库名>/<文件名>`
    pub fn database(id: i64, host: &str, kind_dir: &str, ctr: &str) -> Result<Remote, String> {
        if !crate::dbinst::valid_container(ctr) {
            return Err("容器名里有不支持的字符".into());
        }
        Ok(Remote { id, base: format!("{}/database/{kind_dir}/{ctr}", host_dir(host)?) })
    }
}

/// 脚本片段:把 `$D/<文件>` 上传到存储。远端键 `<base>/<库名>/<文件名>`,库名取文件名最后一个 `_` 之前(时间戳里没有下划线)。
/// 结果写进 `$D/.upload-<文件>`:`ok <字节>` 或 `fail <原因>`;
/// 要求脚本里已有 `$D`、`$U`,函数名 `up_to <文件名>`,返回 helper 的退出码
pub fn upload_fn(r: &Remote) -> String {
    format!(
        r#"up_to() {{ printf 'running\n' >"$D/.upload-$1"; [ -x {h} ] || {{ printf 'fail 服务器上没有 otter-helper,请在「备份存储」里重新测试\n' >"$D/.upload-$1"; return 4; }}; o=$({h} upload --store {id} "$D/$1" {key}/"${{1%_*}}"/"$1" 2>&1); r=$?; if [ "$r" = 0 ]; then printf 'ok %s\n' "$(printf %s "$o" | tail -n1 | cut -d' ' -f2)" >"$D/.upload-$1"; else printf 'fail %s\n' "$(printf %s "$o" | tail -n1 | tr '\t' ' ')" >"$D/.upload-$1"; fi; chown "$U" "$D/.upload-$1" 2>/dev/null; return "$r"; }}; "#,
        h = HELPER,
        id = r.id,
        key = quote(&r.base)
    )
}

/// 补传/重试:把已有的备份文件传到存储,脚本启动后台上传就返回(输出 `started`)
pub fn upload_one_script(r: &Remote, ctr: &str, file: &str) -> Result<String, String> {
    if !crate::dbinst::valid_container(ctr) || !crate::dbinst::valid_backup_file(file) || file.ends_with(".part") {
        return Err("容器名或文件名里有不支持的字符".into());
    }
    Ok(format!(
        r#"U="${{SUDO_USER:-$(id -un)}}"; D="{bk}/{ctr}"; [ -d "$D" ] || D="$(getent passwd "$U" | cut -d: -f6)/otter-backups/{ctr}"; [ -f "$D/"{f} ] || {{ echo "备份文件不存在" >&2; exit 1; }}; {upfn}( trap '' HUP; up_to {f} ) </dev/null >/dev/null 2>&1 & echo started
"#,
        bk = format!("{}/backups", srvdata::DB),
        f = quote(file),
        upfn = upload_fn(r)
    ))
}

/// 脚本片段:清理远端 `<base>/<库名>/` 目录,只留 `keep` 份文件名含 `contains` 的最新备份
pub fn prune_cmd(r: &Remote, db: &str, contains: &str, keep: u32) -> String {
    format!("{HELPER} prune --store {} --prefix {} --keep {keep} --contains {}", r.id, quote(&format!("{}/{db}/", r.base)), quote(contains))
}

/// 解析 `.upload-<文件>` 的内容
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpState {
    Running,
    Ok(u64),
    Fail(String),
}

pub fn parse_upload(s: &str) -> Option<UpState> {
    let l = s.lines().next()?.trim();
    if l == "running" {
        return Some(UpState::Running);
    }
    if let Some(n) = l.strip_prefix("ok ") {
        return Some(UpState::Ok(n.trim().parse().unwrap_or(0)));
    }
    l.strip_prefix("fail ").map(|m| UpState::Fail(m.trim().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> BackupStoreRow {
        BackupStoreRow { id: 1, name: "n".into(), endpoint: "https://s3.x".into(), region: "r".into(), bucket: "b".into(), prefix: "p".into(), path_style: true, access_key: "AK".into(), provider: "custom".into() }
    }

    #[test]
    fn provider_endpoints() {
        assert_eq!(provider("aliyun").endpoint_for("cn-hangzhou", ""), "https://s3.oss-cn-hangzhou.aliyuncs.com");
        assert_eq!(provider("tencent").endpoint_for("ap-shanghai", ""), "https://cos.ap-shanghai.myqcloud.com");
        assert_eq!(provider("aws").endpoint_for("eu-west-1", ""), "https://s3.eu-west-1.amazonaws.com");
        assert_eq!(provider("huawei").endpoint_for("cn-north-4", ""), "https://obs.cn-north-4.myhuaweicloud.com");
        let r2 = provider("cloudflare");
        assert_eq!(r2.endpoint_for("auto", ""), "");
        let e = r2.endpoint_for("auto", "abc123");
        assert_eq!(e, "https://abc123.r2.cloudflarestorage.com");
        assert_eq!(r2.account_of(&e), "abc123");
        assert_eq!(provider("nope").key, "custom");
        for p in PROVIDERS {
            assert!(p.regions.iter().all(|(r, _)| !r.is_empty() && !r.contains(['/', ' '])), "{}", p.key);
        }
    }

    fn rem() -> Remote {
        Remote::database(3, "10.0.0.7", "postgres", "pg").unwrap()
    }

    #[test]
    fn remote_dirs() {
        assert_eq!(rem().base, "10.0.0.7/database/postgres/pg");
        assert_eq!(host_dir("fe80::1").unwrap(), "fe80__1");
        assert_eq!(host_dir("a b/../c").unwrap(), "a_b_.._c");
        assert!(host_dir("..").is_err() && host_dir("  ").is_err());
        assert!(upload_fn(&rem()).contains(r#"'10.0.0.7/database/postgres/pg'/"${1%_*}"/"$1""#));
    }

    #[test]
    fn env_has_all_fields() {
        let e = env_content(&row(), "SK");
        for k in ["ENDPOINT=https://s3.x", "REGION=r", "BUCKET=b", "PREFIX=p", "ACCESS_KEY=AK", "SECRET_KEY=SK", "PATH_STYLE=1"] {
            assert!(e.contains(k), "{k}");
        }
    }

    #[test]
    fn secrets_never_in_scripts() {
        let s = write_env_script(3, true);
        assert!(!s.contains("SK") && s.contains("chmod 600") && s.contains("chmod 700") && s.contains("check --store 3"));
        assert!(!upload_fn(&rem()).contains("SECRET"));
    }

    #[test]
    fn probe_and_version() {
        let (a, o, v) = parse_probe("arch=aarch64\nos=Linux\nver=otter-helper 0.1.0 api=1\n");
        assert_eq!((a.as_str(), o.as_str()), ("aarch64", "Linux"));
        assert!(version_ok(&format!("otter-helper {HELPER_VERSION} api=1")) && !version_ok(&v.replace("0.1.0", "9.9.9")) && !version_ok(""));
    }

    #[test]
    fn upload_state_parse() {
        assert_eq!(parse_upload("ok 1234\n"), Some(UpState::Ok(1234)));
        assert_eq!(parse_upload("fail 连不上\n"), Some(UpState::Fail("连不上".into())));
        assert_eq!(parse_upload(""), None);
    }

    #[test]
    fn db_scripts_with_store() {
        use crate::dbinst::{DbKind, sched_cmd, parse_sched};
        let r = rem();
        let b = DbKind::Postgres.backup_script("pg", "shop", Some(&r)).unwrap();
        assert!(b.contains("up_to()") && b.contains("&& up_to \"$F\""));
        assert!(!DbKind::Postgres.backup_script("pg", "shop", None).unwrap().contains("up_to"));
        let dbs = vec!["shop".to_string(), "log".to_string()];
        let s = DbKind::Postgres.sched_script("pg", "ab12cd", &dbs, 7, Some(&r)).unwrap();
        assert!(s.contains("prune --store 3 --prefix '10.0.0.7/database/postgres/pg/shop/'") && s.contains("--prefix '10.0.0.7/database/postgres/pg/log/'"));
        // 库名互为前缀也没问题:各自一个目录
        let amb = vec!["a".to_string(), "a_b".to_string()];
        let s = DbKind::Postgres.sched_script("pg", "ab12cd", &amb, 7, Some(&r)).unwrap();
        assert!(s.contains("pg/a/'") && s.contains("pg/a_b/'") && !s.contains("远端不自动清理"));
        let cmd = sched_cmd("/x/bin", "pg", "ab12cd", &dbs, 7, Some(3));
        assert_eq!(parse_sched(&cmd).unwrap().store, Some(3));
        assert_eq!(parse_sched(&sched_cmd("/x/bin", "pg", "ab12cd", &dbs, 7, None)).unwrap().store, None);
        let l = crate::dbinst::parse_backups("F\tshop_20261125-101500.dump\t10\t5\nU\tshop_20261125-101500.dump\tok 10\n", "shop");
        assert_eq!(l.files[0].up, Some(UpState::Ok(10)));
    }

    #[test]
    fn prune_quotes() {
        let c = prune_cmd(&Remote { id: 2, base: "h/database/postgres/pg".into() }, "shop", "-ab12.", 5);
        assert!(c.contains("--keep 5") && c.contains("--prefix 'h/database/postgres/pg/shop/'") && c.contains("--contains '-ab12.'"), "{c}");
    }
}
