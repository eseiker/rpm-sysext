use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

/// Run a command, inheriting stdio, and fail if it fails.
pub fn run(cmd: &mut Command) -> Result<()> {
    let st = cmd.status().with_context(|| format!("running {:?}", cmd.get_program()))?;
    if !st.success() {
        bail!("{} failed ({st})", cmd.get_program().to_string_lossy());
    }
    Ok(())
}

/// In the environment, for the build runs in a process of its own.
pub const VERBOSE: &str = "SYSEXT_VERBOSE";

/// Run a command that has a lot to say. On a terminal this is one line about what it does, and
/// the rest only follows if it fails. Everywhere else, the log gets everything.
pub fn run_step(what: &str, mut cmd: Command) -> Result<()> {
    if !std::io::stderr().is_terminal() || std::env::var_os(VERBOSE).is_some() {
        return run(&mut cmd);
    }
    let program = cmd.get_program().to_string_lossy().into_owned();
    let (from, to) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
    cmd.stdin(Stdio::null()).stdout(to.try_clone()?).stderr(to);
    let start = Instant::now();
    let mut child = cmd.spawn().with_context(|| format!("running {program}"))?;
    drop(cmd); // and with it our end for writing
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let (mut from, mut buf) = (fs::File::from(from), [0; 4096]);
        while let Ok(n @ 1..) = from.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut said = Vec::new();
    loop {
        // Without wrapping, the terminal cuts the line where it ends.
        eprint!(
            "\r\x1b[?7l{what}... {}s  \x1b[2m{}\x1b[0m\x1b[K\x1b[?7h",
            start.elapsed().as_secs(),
            last_line(&said)
        );
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(more) => said.extend(more),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let st = child.wait()?;
    let done = if st.success() { "done" } else { "failed" };
    eprintln!("\r{what}... {done}\x1b[K");
    if !st.success() {
        std::io::stderr().write_all(&said)?;
        bail!("{program} failed ({st})");
    }
    Ok(())
}

/// The last complete line with words in it, fit to be shown.
fn last_line(said: &[u8]) -> String {
    let end = said.iter().rposition(|b| b"\r\n".contains(b)).unwrap_or(0);
    said[..end]
        .rsplit(|b| b"\r\n".contains(b))
        .map(|l| String::from_utf8_lossy(l))
        .find(|l| l.chars().any(char::is_alphanumeric))
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
        .replace(char::is_control, "")
}

/// `verb` and what it is about, without going on forever.
pub fn sentence(verb: &str, names: &[String]) -> String {
    const MOST: usize = 4;
    let short = |n: &String| n.rsplit('/').next().unwrap_or(n).to_string();
    let some: Vec<_> = names.iter().take(MOST).map(short).collect();
    let more = match names.len().saturating_sub(MOST) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{verb} {}{more}", some.join(", "))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        assert_eq!(last_line(b""), "");
        assert_eq!(last_line(b"one\n (1/4): a.rpm  1 kB/s\n=====\n\n(2/"), "(1/4): a.rpm 1 kB/s");
        assert_eq!(last_line(b"10%\r20%\r30"), "20%");
        let names = ["a", "/x/b.rpm", "c", "d", "e", "f"].map(String::from);
        assert_eq!(sentence("Installing", &names), "Installing a, b.rpm, c, d and 2 more");
        assert_eq!(sentence("Installing", &names[..1]), "Installing a");
    }
}
