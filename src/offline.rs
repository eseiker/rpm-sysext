//! Sets a system up from outside, for example from its installer: it is mounted somewhere, does
//! not run, and the kernel here may know nothing about SELinux.
use crate::next::NextImage;
use crate::sandbox::{bind, enter_private_mounts, tmpfs, NONE};
use crate::state::{root, tool, EXTENSIONS};
use crate::util::*;
use anyhow::{bail, Context, Result};
use nix::mount::{mount, MsFlags};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The parts of an installed system.
#[derive(Debug, PartialEq)]
struct System {
    image: NextImage,
    etc: PathBuf,
    var: PathBuf,
}

impl System {
    /// `at` is the file system that bootc installed to.
    fn find(at: &Path) -> Result<Self> {
        let mut found = Vec::new();
        for os in subdirs(&at.join("ostree/deploy"))? {
            for d in subdirs(&os.join("deploy"))? {
                let (etc, var) = (d.join("etc"), os.join("var"));
                found.push(System { image: NextImage::Tree(d), etc, var });
            }
        }
        for d in subdirs(&at.join("state/deploy"))? {
            let image = at.join("composefs/images").join(d.file_name().unwrap());
            let var = at.join("state/os/default/var");
            found.push(System { image: NextImage::Composefs(image), etc: d.join("etc"), var });
        }
        match found.len() {
            0 => bail!("no bootc system in {}", at.display()),
            1 => Ok(found.remove(0)),
            n => bail!("{n} deployments in {}, and only a new system has one", at.display()),
        }
    }

    /// Put it together at `to` like it is when it runs. The image stays read-only.
    fn mount(&self, to: &Path) -> Result<()> {
        let image = self.image.mount(to)?;
        let to = &to.join("root");
        fs::create_dir_all(to)?;
        bind(&image, to)?;
        let read_only = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
        mount(NONE, to, NONE, read_only, NONE).context("making the image read-only")?;
        bind(&self.etc, &to.join("etc"))?;
        bind(&self.var, &to.join("var"))?;
        for p in ["dev", "sys"] {
            bind(&Path::new("/").join(p), &to.join(p))?;
        }
        mount(Some("proc"), &to.join("proc"), Some("proc"), MsFlags::empty(), NONE)
            .context("mounting /proc")?;
        tmpfs(to.join("run"), "mode=0755")?;
        tmpfs(to.join("tmp"), "mode=1777")
    }
}

fn subdirs(p: &Path) -> Result<Vec<PathBuf>> {
    let Ok(rd) = fs::read_dir(p) else { return Ok(Vec::new()) };
    let dirs = rd.map(|e| Ok(e?.path())).filter(|p| p.as_ref().map_or(true, |p| p.is_dir()));
    dirs.collect()
}

pub fn main(at: &Path, files: &[PathBuf], packages: &[String]) -> Result<()> {
    let system = System::find(&fs::canonicalize(at)?)?;
    enter_private_mounts()?;
    let work = Path::new("/tmp/sysext-offline");
    fs::create_dir_all(work)?;
    tmpfs(work, "mode=0700")?;
    system.mount(work)?;
    let to = work.join("root");

    let platform = to.join("run/sysext-packages.d");
    fs::create_dir_all(&platform)?;
    for f in files {
        let name = f.file_name().context("not a file")?;
        fs::copy(f, platform.join(name)).with_context(|| format!("copying {}", f.display()))?;
    }
    let me = to.join("run/sysext");
    fs::copy("/proc/self/exe", &me)?;
    fs::set_permissions(&me, fs::Permissions::from_mode(0o755))?;
    let made = resolver(&to)?;

    nix::unistd::chroot(&to)?;
    std::env::set_current_dir("/")?;
    let run_inside = |args: &[&str]| {
        run(Command::new("/run/sysext")
            .args(args)
            .env("SYSTEMD_OFFLINE", "1")
            .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin"))
    };
    let new_var = !Path::new("/var/lib").exists();
    let mut done = run_inside(&["self-install"]);
    if done.is_ok() {
        let mut args = vec![if packages.is_empty() { "rebuild" } else { "install" }];
        args.extend(["--assumeyes", "--staged", "--"]);
        args.extend(packages.iter().map(|p| p.as_str()));
        if packages.is_empty() {
            args.pop();
        }
        done = run_inside(&args);
    }
    if made {
        // Not from the image, and for the network here.
        let _ = fs::remove_file("/etc/resolv.conf");
    }
    // Without a layer there is still the program, and what does not work now may do so later.
    run_inside(&["internal", "label", if new_var { "/var" } else { "" }])?;
    done
}

/// Name resolution as it is here. True if that takes a file in /etc.
fn resolver(to: &Path) -> Result<bool> {
    let Ok(here) = fs::read("/etc/resolv.conf") else { return Ok(false) };
    let p = to.join("etc/resolv.conf");
    if let Ok(target) = fs::read_link(&p) {
        // Relative or not, it is a link into /run if it is one that works.
        let target = target.to_string_lossy().trim_start_matches("../").to_string();
        let target = target.trim_start_matches('/');
        if target.starts_with("run/") {
            let t = to.join(target);
            fs::create_dir_all(t.parent().unwrap())?;
            fs::write(t, here)?;
        }
        return Ok(false);
    }
    let made = !p.exists();
    if made {
        fs::write(&p, "")?;
    }
    let ours = to.join("run/resolv.conf");
    fs::write(&ours, here)?;
    if made {
        fs::copy(&ours, &p)?;
    } else {
        bind(&ours, &p)?;
    }
    Ok(made)
}

/// The kernel gives new files the label of their directory, but not one without SELinux.
/// `var` is all of /var if that was empty before.
pub fn label(var: &str) -> Result<()> {
    if !selinux() || Path::new(ENFORCE).exists() {
        return Ok(());
    }
    // These have labels of their own.
    let mut except = vec![
        root("bin"),
        Path::new(EXTENSIONS).join(format!("{}-cli", tool())),
        "/etc/resolv.conf".into(),
    ];
    except.extend(subdirs(&root("generations"))?.iter().map(|g| g.join(tool())));
    let own = root("");
    let own = own.to_str().context("path")?.trim_end_matches('/');
    let paths = if var.is_empty() { vec!["/etc", own, EXTENSIONS] } else { vec!["/etc", var] };
    let except = except.iter().filter(|p| exists(p)).flat_map(|p| [Path::new("-e"), p]);
    run(Command::new("setfiles").arg("-F").args(except).arg(FILE_CONTEXTS).args(paths))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_both_backends() {
        let t = std::env::temp_dir().join(format!("sysext-offline-{}", std::process::id()));
        let (ostree, composefs) = (t.join("o"), t.join("c"));
        let d = ostree.join("ostree/deploy/default/deploy/c0.0");
        fs::create_dir_all(d.join("etc")).unwrap();
        fs::create_dir_all(composefs.join("state/deploy/ab12/etc")).unwrap();
        fs::create_dir_all(ostree.join("ostree/deploy/default/var")).unwrap();
        let s = System::find(&ostree).unwrap();
        assert_eq!((s.etc, s.var), (d.join("etc"), ostree.join("ostree/deploy/default/var")));
        assert_eq!(s.image, NextImage::Tree(d));
        let s = System::find(&composefs).unwrap();
        assert_eq!(s.image, NextImage::Composefs(composefs.join("composefs/images/ab12")));
        fs::create_dir_all(composefs.join("state/deploy/cd34")).unwrap();
        assert!(System::find(&composefs).is_err() && System::find(&t).is_err());
        fs::remove_dir_all(t).unwrap();
    }
}
