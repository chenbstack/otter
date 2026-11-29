//! SFTP 页的 sudo 兜底真机用例:普通用户(免密 sudo)做不了的新建文件夹、删除、上传落位,换成 `sudo -n sh -c` 重试后真的生效;
//! 没有 sudo 权限的用户得到明确的失败。App 的 SSH 层不在这里(见 orbtest 文档),这里验证脚本和提权包装本身。

use super::harness::{Distro, Vm};
use crate::sftp::{mkdir_script, place_script};
use crate::sysops::{parse_remove, quote, remove_script, Removed};

const RESET: &str = r#"
rm -rf /opt/orbtest-sftp /tmp/.otter-up-orbtest
id orbsftp >/dev/null 2>&1 || useradd -m orbsftp
id orbnosudo >/dev/null 2>&1 || useradd -m orbnosudo
echo 'orbsftp ALL=(ALL) NOPASSWD: ALL' > /etc/sudoers.d/orbsftp
chmod 440 /etc/sudoers.d/orbsftp
rm -f /etc/sudoers.d/orbnosudo
mkdir -p /opt/orbtest-sftp
true
"#;

/// 以登录用户身份跑「sudo -n sh -c 脚本」,和 App 的包装一致
fn as_user(vm: &Vm, user: &str, script: &str) -> (i32, String) {
    vm.run(&format!("runuser -u {user} -- sudo -n sh -c {} 2>&1", quote(script)))
}

fn sftp_sudo(d: Distro) {
    let vm = Vm::shared(d, "sftpsudo", RESET);
    // 登录用户自己做不了(root 所有的目录)
    let (c, _) = vm.run("runuser -u orbsftp -- mkdir /opt/orbtest-sftp/direct 2>&1");
    assert!(c != 0, "普通用户本不该能写 /opt");

    // 新建文件夹(含带单引号的名字)
    let (c, o) = as_user(&vm, "orbsftp", &mkdir_script("/opt/orbtest-sftp/new dir/it's"));
    assert_eq!(c, 0, "{o}");
    assert_eq!(vm.sh("[ -d \"/opt/orbtest-sftp/new dir/it's\" ] && echo yes").trim(), "yes");

    // 上传落位:临时文件由登录用户写,sudo 放到目的并删临时文件
    vm.exec("准备临时文件", "echo hello > /tmp/.otter-up-orbtest && chown orbsftp /tmp/.otter-up-orbtest");
    let (c, o) = as_user(&vm, "orbsftp", &place_script("/tmp/.otter-up-orbtest", "/opt/orbtest-sftp/up.txt"));
    assert_eq!(c, 0, "{o}");
    assert_eq!(vm.sh("cat /opt/orbtest-sftp/up.txt").trim(), "hello");
    assert_eq!(vm.sh("[ -e /tmp/.otter-up-orbtest ] && echo left").trim(), "", "临时文件要清掉");

    // 删除
    let (c, o) = as_user(&vm, "orbsftp", &remove_script("/opt/orbtest-sftp/new dir"));
    assert_eq!(c, 0, "{o}");
    assert_eq!(parse_remove(&o), Removed::Ok, "{o}");
    assert_eq!(vm.sh("[ -e '/opt/orbtest-sftp/new dir' ] && echo left").trim(), "");

    // 没有 sudo 权限的用户:失败,且 stderr 能被认出来(App 据此提示)
    let (c, o) = as_user(&vm, "orbnosudo", &mkdir_script("/opt/orbtest-sftp/nope"));
    assert!(c != 0, "{o}");
    assert!(o.contains("password is required") || o.contains("not in the sudoers") || o.contains("may not run sudo"), "{o}");
    assert_eq!(vm.sh("[ -e /opt/orbtest-sftp/nope ] && echo made").trim(), "");
}

per_distro!(sftp_sudo_fallback, sftp_sudo);
