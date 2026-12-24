use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};

/// Run a command, inheriting stdio, and fail if it fails.
pub fn run(cmd: &mut Command) -> Result<()> {
    let st = cmd.status().with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !st.success() {
        bail!("{} failed ({st})", cmd.get_program().to_string_lossy());
    }
    Ok(())
}

/// Run a command where failure is only worth a warning.
pub fn try_run<I: AsRef<OsStr>>(prog: &str, args: impl IntoIterator<Item = I>) -> bool {
    let out = Command::new(prog).args(args).stdin(Stdio::null()).output();
    match out {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            let e = String::from_utf8_lossy(&o.stderr);
            if !e.trim().is_empty() {
                eprintln!("warning: {prog}: {}", e.trim());
            }
            false
        }
        Err(e) => {
            eprintln!("warning: {prog}: {e}");
            false
        }
    }
}

pub fn output(cmd: &mut Command) -> Result<String> {
    let o = cmd
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !o.status.success() {
        bail!("{} failed ({})", cmd.get_program().to_string_lossy(), o.status);
    }
    Ok(String::from_utf8(o.stdout)?)
}

pub fn sha256(p: &Path) -> Result<String> {
    let mut f = fs::File::open(p).with_context(|| format!("opening {}", p.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn exists(p: &Path) -> bool {
    p.symlink_metadata().is_ok()
}

/// overlayfs marks deletions with a 0:0 character device.
pub fn is_whiteout(m: &fs::Metadata) -> bool {
    m.file_type().is_char_device() && m.rdev() == 0
}

/// Copy one file, link or directory node with owner, mode and file capabilities.
/// SELinux labels are left to restorecon. Returns false for unsupported node types.
pub fn copy_node(src: &Path, dst: &Path) -> Result<bool> {
    let m = src.symlink_metadata()?;
    let ctx = || format!("copying {} to {}", src.display(), dst.display());
    if m.is_dir() {
        fs::create_dir(dst).with_context(ctx)?;
    } else if m.file_type().is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst).with_context(ctx)?;
    } else if m.is_file() {
        fs::copy(src, dst).with_context(ctx)?;
    } else {
        return Ok(false);
    }
    std::os::unix::fs::lchown(dst, Some(m.uid()), Some(m.gid())).with_context(ctx)?;
    if !m.file_type().is_symlink() {
        fs::set_permissions(dst, fs::Permissions::from_mode(m.mode() & 0o7777))?;
        if let Some(c) = xattr::get(src, "security.capability")? {
            xattr::set(dst, "security.capability", &c)?;
        }
    }
    Ok(true)
}

pub const ENFORCE: &str = "/sys/fs/selinux/enforce";
pub const FILE_CONTEXTS: &str = "/etc/selinux/targeted/contexts/files/file_contexts";

/// Does this system use SELinux? While it is not running, its settings have to tell.
pub fn selinux() -> bool {
    if Path::new(ENFORCE).exists() {
        return true;
    }
    let config = fs::read_to_string("/etc/selinux/config").unwrap_or_default();
    std::env::var_os("SYSTEMD_OFFLINE").is_some()
        && Path::new(FILE_CONTEXTS).exists()
        && config.lines().any(|l| matches!(l.trim(), "SELINUX=enforcing" | "SELINUX=permissive"))
}

pub fn restorecon(paths: &[String]) {
    if paths.is_empty() || !Path::new(ENFORCE).exists() {
        return;
    }
    let child = Command::new("xargs")
        .args(["-d", "\n", "restorecon", "-F", "--"])
        .stdin(Stdio::piped())
        .spawn();
    if let Ok(mut c) = child {
        if let Some(mut i) = c.stdin.take() {
            let _ = i.write_all(paths.join("\n").as_bytes());
        }
        let _ = c.wait();
    }
}

pub fn os_release(key: &str) -> Option<String> {
    let s = fs::read_to_string("/etc/os-release").ok()?;
    s.lines()
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.trim_matches('"').to_string())
}

/// curl with the proxy settings dnf uses: sudo drops the environment, dnf.conf stays.
pub fn curl() -> Command {
    let mut c = Command::new("curl");
    c.args(["-fL", "--proto", "=http,https", "--proto-redir", "=https"]);
    let conf = fs::read_to_string("/etc/dnf/dnf.conf").unwrap_or_default();
    for (k, v) in conf.lines().filter_map(|l| l.split_once('=')) {
        match k.trim() {
            "proxy" if !v.trim().is_empty() => c.args(["--proxy", v.trim()]),
            "sslcacert" if !v.trim().is_empty() => c.args(["--cacert", v.trim()]),
            _ => &mut c,
        };
    }
    c
}

pub fn fetch(url: &str) -> Result<String> {
    output(curl().args(["-sS", "--", url]))
}

pub fn confirm(q: &str) -> Result<bool> {
    print!("{q} [y/N]: ");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(matches!(s.trim(), "y" | "Y" | "yes"))
}
