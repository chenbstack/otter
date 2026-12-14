//! Windows 上给所有 exe 嵌入图标(资源管理器、任务栏、开始菜单用)。其它平台什么也不做。
/// 安装程序的内嵌内容:带 `payload` 特性时把已构建好的 otter-gui / otter 压缩进 OUT_DIR(安装时再解压,
/// 安装包体积约减半);没有该特性时写两个空文件,让 `include_bytes!` 仍然能编译。
fn pack_payload() {
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let with = std::env::var_os("CARGO_FEATURE_PAYLOAD").is_some();
    let ext = if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") { ".exe" } else { "" };
    for (src, dst) in [("otter-gui", "gui.gz"), ("otter", "cli.gz")] {
        let mut bytes = Vec::new();
        if with {
            let path = format!("target/release/{src}{ext}");
            println!("cargo:rerun-if-changed={path}");
            let data = std::fs::read(&path).unwrap_or_else(|e| panic!("payload 特性需要先构建 {path}: {e}"));
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            enc.write_all(&data).unwrap();
            bytes = enc.finish().unwrap();
        }
        std::fs::write(out.join(dst), bytes).unwrap();
    }
}

/// 服务器端小工具 otter-helper 的内嵌:把 `target/helper/<架构>/otter-helper`(`scripts/build-helper.sh` 产出)
/// 压缩进 OUT_DIR;没构建过就写空文件,App 里相关功能会提示「这个版本没有带 helper」。版本号取自 helper/Cargo.toml。
fn pack_helper() {
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for arch in ["x86_64", "aarch64"] {
        let path = format!("target/helper/{arch}/otter-helper");
        println!("cargo:rerun-if-changed={path}");
        let mut bytes = Vec::new();
        if let Ok(data) = std::fs::read(&path) {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            enc.write_all(&data).unwrap();
            bytes = enc.finish().unwrap();
        }
        std::fs::write(out.join(format!("helper-{arch}.gz")), bytes).unwrap();
    }
    println!("cargo:rerun-if-changed=helper/Cargo.toml");
    let toml = std::fs::read_to_string("helper/Cargo.toml").unwrap_or_default();
    let ver = toml.lines().find_map(|l| l.trim().strip_prefix("version = \"").and_then(|v| v.strip_suffix('"'))).unwrap_or("0.0.0");
    println!("cargo:rustc-env=HELPER_VERSION={ver}");
}

fn pack_logd() {
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for arch in ["x86_64", "aarch64"] {
        let path = format!("target/logd/{arch}/otter-logd");
        println!("cargo:rerun-if-changed={path}");
        let mut bytes = Vec::new();
        if let Ok(data) = std::fs::read(&path) {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            enc.write_all(&data).unwrap();
            bytes = enc.finish().unwrap();
        }
        std::fs::write(out.join(format!("logd-{arch}.gz")), bytes).unwrap();
    }
    println!("cargo:rerun-if-changed=logd/Cargo.toml");
    let toml = std::fs::read_to_string("logd/Cargo.toml").unwrap_or_default();
    let ver = toml
        .lines()
        .find_map(|l| l.trim().strip_prefix("version = \"").and_then(|v| v.strip_suffix('"')))
        .unwrap_or("0.0.0");
    println!("cargo:rustc-env=LOGD_VERSION={ver}");
}

fn pack_guard() {
    use std::io::Write;
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    for arch in ["x86_64", "aarch64"] {
        let path = format!("target/guard/{arch}/otter-guard");
        println!("cargo:rerun-if-changed={path}");
        let mut bytes = Vec::new();
        if let Ok(data) = std::fs::read(&path) {
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
            enc.write_all(&data).unwrap();
            bytes = enc.finish().unwrap();
        }
        std::fs::write(out.join(format!("guard-{arch}.gz")), bytes).unwrap();
    }
    println!("cargo:rerun-if-changed=guard/Cargo.toml");
    let toml = std::fs::read_to_string("guard/Cargo.toml").unwrap_or_default();
    let ver = toml
        .lines()
        .find_map(|l| l.trim().strip_prefix("version = \"").and_then(|v| v.strip_suffix('"')))
        .unwrap_or("0.0.0");
    println!("cargo:rustc-env=GUARD_VERSION={ver}");
}

fn main() {
    pack_payload();
    pack_helper();
    pack_logd();
    pack_guard();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/logo/otter.ico");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/logo/otter.ico");
        res.set("ProductName", "Otter");
        res.set("FileDescription", "Otter");
        if let Err(e) = res.compile() {
            println!("cargo:warning=嵌入图标失败: {e}");
        }
    }
}
