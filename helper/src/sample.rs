//! 资源监控采样(决策 0020):一次进程读完 /proc,输出和 App 里 `monitor::SAMPLE_CMD` 同样的分段文本
//! (`##stat`、`##mem`、`##net`、`##disk`、`##load`,加 `--procs` 时再有 `##pinfo`、`##ps`),App 的解析不用改。
//! 取代每帧十几次 `grep`/`cat`/`ps`/`awk` 的 fork。主机信息、磁盘用量、温度仍由 shell 补(不常变或要 statvfs)。
use std::collections::HashMap;
use std::fmt::Write;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const MEM_KEYS: [&str; 7] = ["MemTotal:", "MemFree:", "MemAvailable:", "Buffers:", "Cached:", "SwapTotal:", "SwapFree:"];

fn read(p: &Path) -> String {
    std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
}

/// uid → 用户名(读 /etc/passwd,读不到就用数字)
fn users(passwd: &str) -> HashMap<u32, String> {
    passwd.lines().filter_map(|l| {
        let mut f = l.split(':');
        let name = f.next()?;
        f.next()?;
        Some((f.next()?.parse().ok()?, name.to_string()))
    }).collect()
}

/// 一个进程:(pid, 用户, 线程数, 命令行, 名字, cpu 时间, rss 页数)
fn proc_row(dir: &Path, pid: u32, us: &HashMap<u32, String>) -> Option<(u32, String, String, String, String, u64, u64)> {
    let st = read(&dir.join("stat"));
    let (a, b) = (st.find('(')?, st.rfind(')')?);
    let comm = st.get(a + 1..b)?.to_string();
    let f: Vec<&str> = st.get(b + 2..)?.split(' ').collect();
    let ticks = f.get(11)?.parse::<u64>().ok()? + f.get(12)?.parse::<u64>().ok()?;
    let rss = f.get(21)?.parse::<u64>().ok()?;
    let nlwp = f.get(17)?.to_string();
    let uid = std::fs::metadata(dir).map(|m| m.uid()).unwrap_or(0);
    let user = us.get(&uid).cloned().unwrap_or_else(|| uid.to_string());
    let mut args: String = read(&dir.join("cmdline")).split('\0').filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ");
    if args.is_empty() {
        args = format!("[{comm}]");
    }
    let args: String = args.chars().filter(|c| !c.is_control()).take(240).collect();
    Some((pid, user, nlwp, args, comm, ticks, rss))
}

/// 主机信息(第一帧用):主机名、`uname -sr`、架构、系统名、CPU 型号,各占一行,缺的留空行(App 按行号取)。
/// 架构取自这个二进制自己的编译目标(推给服务器的 helper 本来就按服务器架构选)
fn host(proc: &Path, os_release: &Path) -> String {
    let one = |p: &str| read(&proc.join(p)).trim().to_string();
    let pretty = read(os_release)
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        .unwrap_or_default();
    let model = read(&proc.join("cpuinfo")).lines().find(|l| l.starts_with("model name")).and_then(|l| l.split_once(':')).map(|(_, v)| v.trim().to_string()).unwrap_or_default();
    format!("##host\n{}\n{} {}\n{}\n{pretty}\n{model}\n", one("sys/kernel/hostname"), one("sys/kernel/ostype"), one("sys/kernel/osrelease"), std::env::consts::ARCH)
}

/// 温度:第一个热区的毫摄氏度(没有就是空段,和原来的 `cat` 一致)
fn temp(sys: &Path) -> String {
    format!("##temp\n{}", read(&sys.join("class/thermal/thermal_zone0/temp")))
}

/// `host`/`temp`:要不要带主机信息、温度(`sys` 是 /sys 的位置,`os_release` 是 /etc/os-release)
pub struct Extra<'a> {
    pub host: bool,
    pub temp: bool,
    pub sys: &'a Path,
    pub os_release: &'a Path,
}

pub fn sample(proc: &Path, passwd: &Path, procs: bool) -> String {
    sample_with(proc, passwd, procs, None)
}

pub fn sample_with(proc: &Path, passwd: &Path, procs: bool, extra: Option<&Extra>) -> String {
    let mut o = String::new();
    if let Some(x) = extra {
        if x.host {
            o.push_str(&host(proc, x.os_release));
        }
        if x.temp {
            o.push_str(&temp(x.sys));
        }
    }
    o.push_str("##stat\n");
    for l in read(&proc.join("stat")).lines().filter(|l| l.starts_with("cpu")) {
        let _ = writeln!(o, "{l}");
    }
    o.push_str("##mem\n");
    for l in read(&proc.join("meminfo")).lines().filter(|l| MEM_KEYS.iter().any(|k| l.starts_with(k))) {
        let _ = writeln!(o, "{l}");
    }
    let _ = write!(o, "##net\n{}##disk\n{}##load\n{}{}", read(&proc.join("net/dev")), read(&proc.join("diskstats")), read(&proc.join("loadavg")), read(&proc.join("uptime")));
    if procs {
        let us = users(&read(passwd));
        let mut rows: Vec<_> = std::fs::read_dir(proc)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                proc_row(&e.path(), pid, &us)
            })
            .collect();
        rows.sort_by_key(|r| r.0);
        o.push_str("##pinfo\n");
        for r in &rows {
            let _ = writeln!(o, "{} {} {} {}", r.0, r.1, r.2, r.3);
        }
        o.push_str("##ps\n");
        for r in &rows {
            let _ = writeln!(o, "{}\t{}\t{}\t{}", r.0, r.4, r.5, r.6);
        }
    }
    o
}

fn df_output() -> String {
    use std::process::Command;
    let out = Command::new("df")
        .args(["-P", "-B1", "-x", "tmpfs", "-x", "devtmpfs", "-x", "squashfs", "-x", "overlay", "-x", "efivarfs"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .or_else(|| Command::new("df").arg("-P").output().ok());
    out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// 持续流式采样模式：每秒输出一帧（`##end` 结尾），替代外层 `bash -c` while 循环。
/// stdout 断开（SSH 通道关闭）时自动退出，不留僵尸进程。
pub fn stream_loop() {
    use std::io::Write as _;
    let proc = Path::new("/proc");
    if !proc.join("stat").exists() {
        println!("##unsupported");
        return;
    }
    let passwd = Path::new("/etc/passwd");
    let sys = Path::new("/sys");
    let os_rel = Path::new("/etc/os-release");
    let mut out = std::io::stdout().lock();
    let mut i: u64 = 0;
    loop {
        let slow = i == 1 || i % 2 == 0;
        let x = Extra { host: i == 0, temp: slow, sys, os_release: os_rel };
        let mut frame = sample_with(proc, passwd, slow, Some(&x));
        if slow {
            frame.push_str("##df\n");
            frame.push_str(&df_output());
            if !frame.ends_with('\n') {
                frame.push('\n');
            }
        }
        frame.push_str("##end\n");
        if out.write_all(frame.as_bytes()).is_err() || out.flush().is_err() {
            break;
        }
        i = i.wrapping_add(1);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_proc() {
        let d = std::env::temp_dir().join(format!("otter-sample-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("net")).unwrap();
        std::fs::create_dir_all(d.join("42")).unwrap();
        std::fs::write(d.join("stat"), "cpu  1 2 3 4 5 6 7 8\ncpu0 1 2 3 4 5 6 7 8\nintr 9\n").unwrap();
        std::fs::write(d.join("meminfo"), "MemTotal: 100 kB\nMemFree: 50 kB\nSlab: 1 kB\nSwapFree: 0 kB\n").unwrap();
        std::fs::write(d.join("net/dev"), "net\n").unwrap();
        std::fs::write(d.join("diskstats"), "disk\n").unwrap();
        std::fs::write(d.join("loadavg"), "0.1 0.2 0.3 1/2 3\n").unwrap();
        std::fs::write(d.join("uptime"), "99.5 88.0\n").unwrap();
        std::fs::write(d.join("42/stat"), "42 (my (weird) name) S 1 42 42 0 -1 4194560 100 0 0 0 7 5 0 0 20 0 3 0 100 1000 77 18446744073709551615").unwrap();
        std::fs::write(d.join("42/cmdline"), b"/usr/bin/x\0--flag\0a b\0").unwrap();
        std::fs::create_dir_all(d.join("43")).unwrap();
        std::fs::write(d.join("43/stat"), "43 (kworker/0:1) I 2 0 0 0 -1 69238880 0 0 0 0 0 1 0 0 0 0 1 0 5 0 0 0").unwrap();
        std::fs::write(d.join("passwd"), "root:x:0:0:r:/root:/bin/sh\n").unwrap();
        let out = sample(&d, &d.join("passwd"), true);
        assert!(out.contains("##stat\ncpu  1 2 3 4 5 6 7 8\ncpu0 1 2 3 4 5 6 7 8\n##mem\nMemTotal: 100 kB\nMemFree: 50 kB\nSwapFree: 0 kB\n##net\nnet\n##disk\ndisk\n##load\n0.1 0.2 0.3 1/2 3\n99.5 88.0\n"), "{out}");
        assert!(!out.contains("Slab") && !out.contains("intr"), "{out}");
        // ticks = utime(7) + stime(5);rss 页数 77;线程 3;名字含括号
        assert!(out.contains("42\tmy (weird) name\t12\t77\n"), "{out}");
        assert!(out.contains("\n42 ") && out.contains(" 3 /usr/bin/x --flag a b\n"), "{out}");
        assert!(out.contains(" [kworker/0:1]\n"), "{out}");
        // 不带 --procs 就没有进程段
        let fast = sample(&d, &d.join("passwd"), false);
        assert!(!fast.contains("##ps") && !fast.contains("##pinfo"));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn host_and_temp() {
        let d = std::env::temp_dir().join(format!("otter-sample-h-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sys/kernel")).unwrap();
        std::fs::create_dir_all(d.join("sysfs/class/thermal/thermal_zone0")).unwrap();
        std::fs::write(d.join("sys/kernel/hostname"), "box\n").unwrap();
        std::fs::write(d.join("sys/kernel/ostype"), "Linux\n").unwrap();
        std::fs::write(d.join("sys/kernel/osrelease"), "6.1.0-x\n").unwrap();
        std::fs::write(d.join("cpuinfo"), "processor\t: 0\nmodel name\t: Fancy CPU @ 3GHz\n").unwrap();
        std::fs::write(d.join("os-release"), "NAME=Debian\nPRETTY_NAME=\"Debian GNU/Linux 13 (trixie)\"\n").unwrap();
        std::fs::write(d.join("sysfs/class/thermal/thermal_zone0/temp"), "60000\n").unwrap();
        let x = Extra { host: true, temp: true, sys: &d.join("sysfs"), os_release: &d.join("os-release") };
        let out = sample_with(&d, &d.join("none"), false, Some(&x));
        assert!(out.starts_with(&format!("##host\nbox\nLinux 6.1.0-x\n{}\nDebian GNU/Linux 13 (trixie)\nFancy CPU @ 3GHz\n##temp\n60000\n", std::env::consts::ARCH)), "{out}");
        // 缺 os-release、cpuinfo:留空行,位置不变
        std::fs::remove_file(d.join("os-release")).unwrap();
        std::fs::remove_file(d.join("cpuinfo")).unwrap();
        let out = sample_with(&d, &d.join("none"), false, Some(&Extra { host: true, temp: false, ..x }));
        assert!(out.starts_with(&format!("##host\nbox\nLinux 6.1.0-x\n{}\n\n\n##stat", std::env::consts::ARCH)), "{out}");
        assert!(!out.contains("##temp"));
        std::fs::remove_dir_all(&d).ok();
    }

    /// 在 Linux 上和真实 /proc 对一下:能读出 CPU、内存和自己这个进程
    #[test]
    fn real_proc_has_self() {
        if !Path::new("/proc/stat").exists() {
            return;
        }
        let out = sample(Path::new("/proc"), Path::new("/etc/passwd"), true);
        assert!(out.contains("##stat\ncpu ") && out.contains("MemTotal:"), "{out}");
        assert!(out.contains(&format!("\n{} ", std::process::id())), "{out}");
    }
}
