//! The build sandbox: a private mount namespace where /usr, /etc and /opt are writable
//! overlays on top of the *base* image and /var, /run, /tmp are scratch.
use anyhow::{bail, Context, Result};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::sched::{unshare, CloneFlags};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const NONE: Option<&str> = None;

pub fn enter_private_mounts() -> Result<()> {
    unshare(CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWIPC)
        .context("unshare (are you root?)")?;
    mount(NONE, "/", NONE, MsFlags::MS_REC | MsFlags::MS_PRIVATE, NONE)
        .context("making / private")?;
    Ok(())
}

/// (fstype, source) of the topmost mount exactly at `target`.
fn top_mount(target: &str) -> Result<Option<(String, String)>> {
    let mi = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(mi
        .lines()
        .rfind(|l| l.split(' ').nth(4) == Some(target))
        .and_then(|l| l.split_once(" - "))
        .and_then(|(_, r)| {
            let mut f = r.split(' ');
            Some((f.next()?.to_string(), f.next()?.to_string()))
        }))
}

/// Has something else than systemd-sysext put a writable overlay on /usr?
pub fn usr_overlay() -> Result<bool> {
    let mi = fs::read_to_string("/proc/self/mountinfo")?;
    Ok(mi.lines().any(is_usr_overlay))
}

fn is_usr_overlay(line: &str) -> bool {
    let Some((mount, fs)) = line.split_once(" - ") else { return false };
    let mount: Vec<_> = mount.split(' ').collect();
    let writable = mount.get(5).is_some_and(|o| o.split(',').any(|o| o == "rw"));
    mount.get(4) == Some(&"/usr")
        && writable
        && fs.starts_with("overlay ")
        && !fs.starts_with("overlay sysext ")
        && fs.contains("upperdir=")
}

/// An image to look at.
pub struct Image {
    /// `/` for the running one, without layers. Its /usr is the one of the image.
    pub root: PathBuf,
    /// The same without anything that is mounted on it, which shows the /var of the image.
    pub bare: PathBuf,
}

impl Image {
    /// The booted image. In a private mount namespace, after `reveal_base`.
    pub fn booted(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        mount(Some("/"), dir, NONE, MsFlags::MS_BIND, NONE).context("binding the root")?;
        Ok(Image { root: "/".into(), bare: dir.into() })
    }

    pub fn unpacked(root: PathBuf) -> Self {
        Image { bare: root.clone(), root }
    }
}

/// Peel merged extensions off so that we see the image as it was booted.
pub fn reveal_base() -> Result<()> {
    for t in ["/usr", "/opt"] {
        while let Some((fstype, source)) = top_mount(t)? {
            if fstype != "overlay" || source != "sysext" {
                break;
            }
            umount2(t, MntFlags::MNT_DETACH).with_context(|| format!("revealing base {t}"))?;
        }
    }
    Ok(())
}

pub fn assert_usr_locked() -> Result<()> {
    let probe = Path::new("/usr/.sysext-probe");
    if fs::File::create(probe).is_ok() {
        let _ = fs::remove_file(probe);
        bail!(
            "/usr is writable: a transient overlay (bootc usr-overlay) is active, or this is not \
             an image-based system. Reboot to drop the overlay and try again."
        );
    }
    Ok(())
}

/// Identity of the base image. Layers are only valid for the package set they were built on.
pub fn base_id(image: &Image) -> Result<String> {
    Ok(crate::db::host()?.identity(image)?[..16].to_string())
}

pub const LABEL: &str = "security.selinux";

/// Confined scriptlet domains should see the labels they expect on scratch directories.
fn copy_label(src: &Path, dst: &Path) {
    if let Ok(Some(l)) = xattr::get(src, LABEL) {
        let _ = xattr::set(dst, LABEL, &l);
    }
}

fn overlay(target: &str, lower: &Path, upper: &Path, work: &Path) -> Result<()> {
    fs::create_dir_all(upper)?;
    fs::create_dir_all(work)?;
    fs::set_permissions(upper, fs::metadata(lower)?.permissions())?;
    copy_label(lower, upper);
    // Keep the upper layer self-contained: it is read back without its lower layer's help.
    let opts = format!(
        "redirect_dir=off,metacopy=off,index=off,lowerdir={},upperdir={},workdir={}",
        lower.display(),
        upper.display(),
        work.display()
    );
    mount(Some("sysext-build"), target, Some("overlay"), MsFlags::empty(), Some(opts.as_str()))
        .with_context(|| format!("mounting a writable overlay on {target}"))
}

pub fn bind(src: &Path, dst: &Path) -> Result<()> {
    mount(Some(src), dst, NONE, MsFlags::MS_BIND | MsFlags::MS_REC, NONE)
        .with_context(|| format!("binding {} to {}", src.display(), dst.display()))
}

fn read_only(target: &str) -> Result<()> {
    let f = MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY;
    let keep = MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC | MsFlags::MS_NODEV;
    mount(NONE, target, NONE, f | keep, NONE).with_context(|| format!("making {target} read-only"))
}

pub fn tmpfs(target: impl AsRef<Path>, mode: &str) -> Result<()> {
    let target = target.as_ref();
    let label = xattr::get(target, LABEL).ok().flatten();
    mount(Some("tmpfs"), target, Some("tmpfs"), MsFlags::empty(), Some(mode))
        .with_context(|| format!("mounting tmpfs on {}", target.display()))?;
    if let Some(l) = label {
        let _ = xattr::set(target, LABEL, &l);
    }
    Ok(())
}

const FILE_CONTEXTS: &str = "selinux/targeted/contexts/files/file_contexts";

pub struct Layout {
    pub work: PathBuf,
    /// Becomes the extension image: contains `usr` and possibly `opt`.
    pub image: PathBuf,
    pub etc_upper: PathBuf,
    /// The host's /etc as it is outside the sandbox.
    pub etc_host: PathBuf,
    pub var: PathBuf,
    /// SELinux labels of the image the layer is for.
    pub file_contexts: PathBuf,
}

impl Layout {
    pub fn new(work: &Path) -> Self {
        Layout {
            work: work.into(),
            image: work.join("image"),
            etc_upper: work.join("etc.upper"),
            etc_host: work.join("etc.host"),
            var: work.join("var"),
            file_contexts: work.join("etc.host").join(FILE_CONTEXTS),
        }
    }
}

/// Mount everything. After this returns, host /var is only reachable through the paths in
/// `Layout`, which keep working because they were opened below a bind of the work directory.
///
/// /usr and /opt come from `image`, which may be the one that boots next. /etc is still the
/// current one: bootc carries it over to the new image on shutdown.
pub fn setup(work_on_host: &Path, caches: &[&str], image: &Image) -> Result<Layout> {
    let mut l = Layout::new(work_on_host);
    let base = &image.root;
    if base != Path::new("/") {
        for etc in ["etc", "usr/etc"] {
            let p = base.join(etc).join(FILE_CONTEXTS);
            if p.exists() {
                l.file_contexts = p;
                break;
            }
        }
    }
    for d in [&l.image, &l.etc_host, &l.var] {
        fs::create_dir_all(d)?;
    }
    fs::set_permissions(&l.image, fs::Permissions::from_mode(0o755))?;

    // Read before /run disappears: resolv.conf is often a link into it.
    let resolv = fs::read("/etc/resolv.conf").ok();
    let resolv_target = fs::canonicalize("/etc/resolv.conf").ok();

    bind(Path::new("/etc"), &l.etc_host)?;
    overlay("/usr", &base.join("usr"), &l.image.join("usr"), &l.work.join("usr.work"))?;
    overlay("/etc", Path::new("/etc"), &l.etc_upper, &l.work.join("etc.work"))?;
    let is_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    if is_dir(Path::new("/opt")) && is_dir(&base.join("opt")) {
        overlay("/opt", &base.join("opt"), &l.image.join("opt"), &l.work.join("opt.work"))?;
    }

    populate_var(&l.var)?;
    // Downloads and saved local packages stay visible inside.
    let mut shared: Vec<_> = caches.iter().map(|c| (*c, *c)).collect();
    let local = format!("lib/{}/local", crate::state::tool());
    shared.push(("local", &local));
    for (host, inside) in shared {
        let (src, dst) = (crate::state::root(host), l.var.join(inside));
        fs::create_dir_all(&src)?;
        fs::create_dir_all(&dst)?;
        bind(&src, &dst)?;
    }
    // Keep the whole work tree reachable at the same path once /var is replaced.
    let hold = l.var.join(work_on_host.strip_prefix("/var")?);
    fs::create_dir_all(&hold)?;
    bind(work_on_host, &hold)?;
    bind(&l.var, Path::new("/var"))?;

    // The kernel is shared. Without this a scriptlet could load SELinux policy or AppArmor profiles, trigger
    // device events or change other settings of the running system, even in a dry run.
    // libselinux takes a read-only selinuxfs as "disabled", which is what we want: labels
    // are set at the end, from the host's policy.
    for p in ["/sys/fs/selinux", "/sys/kernel/security", "/sys"] {
        if top_mount(p)?.is_some() {
            read_only(p)?;
        }
    }

    tmpfs("/run", "mode=0755")?;
    tmpfs("/tmp", "mode=1777")?;
    if Path::new("/boot").is_dir() {
        tmpfs("/boot", "mode=0700")?;
    }
    fs::create_dir_all("/run/lock")?;
    if let (Some(c), Some(t)) = (resolv, resolv_target) {
        if t.starts_with("/run") {
            fs::create_dir_all(t.parent().unwrap())?;
            fs::write(&t, &c)?;
        }
        // It may also be a mount of its own, which the overlay on /etc does not show.
        let p = Path::new("/etc/resolv.conf");
        if fs::read(p).ok().as_ref() != Some(&c) {
            let _ = fs::remove_file(p);
            fs::write(p, &c)?;
        }
    }
    Ok(l)
}

/// An empty /var with the host's top-level shape, like in a container build.
fn populate_var(var: &Path) -> Result<()> {
    fs::set_permissions(var, fs::Permissions::from_mode(0o755))?;
    copy_label(Path::new("/var"), var);
    for e in fs::read_dir("/var")? {
        let e = e?;
        let (m, dst) = (e.path().symlink_metadata()?, var.join(e.file_name()));
        if m.is_dir() || m.file_type().is_symlink() {
            crate::util::copy_node(&e.path(), &dst)?;
            if m.is_dir() {
                copy_label(&e.path(), &dst);
            }
        }
    }
    for d in ["cache", "lib", "log", "tmp", "roothome", "opt", "home"] {
        fs::create_dir_all(var.join(d))?;
    }
    fs::set_permissions(var.join("tmp"), fs::Permissions::from_mode(0o1777))?;
    // `alternatives` keeps its database here and needs to see existing entries.
    let alt = Path::new("/var/lib/alternatives");
    if alt.is_dir() {
        let dst = var.join("lib/alternatives");
        fs::create_dir_all(&dst)?;
        for e in fs::read_dir(alt)? {
            let e = e?;
            crate::util::copy_node(&e.path(), &dst.join(e.file_name()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_usr_overlay;

    #[test]
    fn transient_overlay() {
        let ours =
            "177 88 0:57 / /usr rw,nodev shared:23 - overlay sysext rw,lowerdir=/a,upperdir=/b";
        let bootc = "90 28 0:52 / /usr rw,relatime - overlay overlay rw,lowerdir=/usr,upperdir=/x";
        let container =
            "91 28 0:52 /usr /usr ro,relatime - overlay overlay rw,lowerdir=/l,upperdir=/x";
        assert!(is_usr_overlay(bootc));
        assert!(!is_usr_overlay(ours) && !is_usr_overlay(container));
    }
}
