//! Builds a generation. Runs in a child process because it rearranges its own mounts.
use crate::sandbox::{self, Layout};
use crate::state::*;
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use walkdir::WalkDir;

#[derive(Serialize, Deserialize)]
pub struct Job {
    pub request: Request,
    /// The generation whose /etc files are currently in place.
    pub previous: Option<Manifest>,
    pub refresh: bool,
    pub cache_only: bool,
}

/// Files whose lines are merged by key instead of being replaced.
pub const MERGED: &[&str] = &["passwd", "group", "shadow", "gshadow", "subuid", "subgid", "shells"];

type Pkgs = BTreeMap<String, String>;

pub fn main(work: &Path) -> Result<()> {
    let job: Job = read_json(&work.join("job.json"))?.context("missing job")?;
    sandbox::enter_private_mounts()?;
    sandbox::reveal_base()?;
    sandbox::assert_usr_locked()?;
    let base_id = sandbox::base_id()?;
    let l = sandbox::setup(work)?;

    if let Some(prev) = &job.previous {
        forget_previous_etc(prev)?;
    }

    let before = installed()?;
    let dnf = Dnf::new(&job)?;
    let r = &job.request;
    // An image update may have dropped the package on its own.
    let remove: Vec<_> = r.override_remove.iter().filter(|p| provided(p)).cloned().collect();
    if !remove.is_empty() {
        dnf.run("remove", &["--setopt=clean_requirements_on_remove=False".into()], &remove)?;
    }
    let (repl_files, repl_names) = split_local(&r.override_replace);
    if !repl_names.is_empty() {
        dnf.run("upgrade", &[], &repl_names)?;
    }
    if !repl_files.is_empty() {
        dnf.run("install", &["--allowerasing".into()], &repl_files)?;
    }

    // Everything the image ships stays as it is: hide newer versions from the solver, so it
    // picks versions that fit the image or fails, instead of upgrading the image piecemeal.
    let locked = installed()?;
    let (mut inactive, mut specs): (Vec<_>, Vec<_>) =
        r.packages.iter().cloned().partition(|p| provided(p));
    for (name, file) in &r.local {
        if provided(name) {
            inactive.push(file.clone());
        } else {
            specs.push(format!("{ROOT}/local/{file}"));
        }
    }
    if !specs.is_empty() {
        let mut names: Vec<_> =
            locked.keys().filter_map(|k| k.rsplit_once('.')).map(|k| k.0).collect();
        names.dedup();
        dnf.run("install", &[format!("--exclude={}", names.join(","))], &specs)?;
    }
    let after = installed()?;
    for (k, v) in &locked {
        if after.get(k) != Some(v) {
            bail!(
                "{k} belongs to the base image but the transaction would change it; use `override`"
            );
        }
    }

    let packages = diff(&before, &after);
    let mut m = Manifest {
        base_id,
        base_name: os_release("PRETTY_NAME").unwrap_or_default(),
        request: r.clone(),
        created: chrono::Utc::now().timestamp(),
        build: fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().into(),
        inactive,
        ..Default::default()
    };
    scan_usr(&l, &mut m)?;
    collect_etc(&l, &mut m)?;
    collect_var(&l)?;
    m.packages = packages;
    write_image(&l, work, &m.build)?;
    write_json(&work.join("manifest.json"), &m)
}

fn split_local(specs: &[String]) -> (Vec<String>, Vec<String>) {
    specs.iter().cloned().partition(|s| s.starts_with('/'))
}

/// Does an installed package already satisfy this request? Globs and groups are left to dnf.
fn provided(spec: &str) -> bool {
    !spec.starts_with('@')
        && !spec.contains(['*', '?', '['])
        && Command::new("rpm")
            .args(["-q", "--whatprovides", spec])
            .output()
            .is_ok_and(|o| o.status.success())
}

fn installed() -> Result<Pkgs> {
    let s = output(Command::new("rpm").args(["-qa", "--qf", "%{NAME}.%{ARCH}\t%{EVR}\n"]))?;
    let mut out: Pkgs = BTreeMap::new();
    for (k, v) in s.lines().filter_map(|l| l.split_once('\t')) {
        if k.starts_with("gpg-pubkey.") {
            continue;
        }
        // Install-only packages can be there more than once.
        out.entry(k.into()).and_modify(|e| *e = format!("{e},{v}")).or_insert_with(|| v.into());
    }
    Ok(out)
}

pub fn diff(a: &Pkgs, b: &Pkgs) -> PkgDiff {
    let mut d = PkgDiff::default();
    for (k, v) in b {
        match a.get(k) {
            None => {
                d.added.insert(k.clone(), v.clone());
            }
            Some(o) if o != v => {
                d.changed.insert(k.clone(), (o.clone(), v.clone()));
            }
            _ => {}
        }
    }
    for (k, v) in a {
        if !b.contains_key(k) {
            d.removed.insert(k.clone(), v.clone());
        }
    }
    d
}

pub fn dnf_program() -> Result<&'static str> {
    ["dnf5", "dnf"]
        .into_iter()
        .find(|p| Path::new("/usr/bin").join(p).exists())
        .context("neither dnf5 nor dnf is installed in the base image")
}

struct Dnf {
    program: &'static str,
    options: Vec<String>,
}

impl Dnf {
    fn new(job: &Job) -> Result<Self> {
        let mut options = vec!["-y".to_string(), "--setopt=keepcache=True".into()];
        if job.refresh {
            options.push("--refresh".into());
        }
        if job.cache_only {
            options.push("--cacheonly".into());
        }
        options.extend(job.request.dnf_options.iter().cloned());
        Ok(Dnf { program: dnf_program()?, options })
    }

    fn run(&self, verb: &str, extra: &[String], specs: &[String]) -> Result<()> {
        // Own pid namespace: scriptlets cannot see or signal host processes, and with /run
        // hidden they cannot talk to the host's systemd either.
        const EXEC: &str =
            "mount --bind /proc/sys /proc/sys && mount -o remount,bind,ro /proc/sys && exec \"$@\"";
        run(Command::new("unshare")
            .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
            .args(["/bin/sh", "-c", EXEC, "sh", self.program, verb])
            .args(&self.options)
            .args(extra)
            .arg("--")
            .args(specs)
            .env("SYSTEMD_OFFLINE", "1")
            .env("HOME", "/root"))
        .map_err(|_| anyhow::anyhow!("`{} {verb} {}` failed", self.program, specs.join(" ")))
    }
}

/// Start from an /etc without the files of the running generation, so that the result does
/// not depend on what was installed before. Files the user has edited are theirs and stay.
///
/// Repository definitions stay: with a layered `epel-release`, the packages requested next to
/// it can only be found through the files it installed.
fn forget_previous_etc(prev: &Manifest) -> Result<()> {
    for (rel, e) in prev.etc.iter().rev().filter(|(r, _)| !is_repo_config(r)) {
        let p = Path::new("/etc").join(rel);
        if *e == EtcEntry::Dir {
            let _ = fs::remove_dir(&p);
        } else if crate::etc::matches(&p, e)? {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn is_repo_config(rel: &str) -> bool {
    ["yum.repos.d/", "pki/rpm-gpg/", "dnf/", "yum/"].iter().any(|d| rel.starts_with(d))
}

fn scan_usr(l: &Layout, m: &mut Manifest) -> Result<()> {
    let usr = l.image.join("usr");
    // Which package a file is from tells later whether it changed.
    let owner = |path: String| -> Result<String> {
        let o = Command::new("rpm").args(["-qf", "--qf", "%{NVRA}\n", &path]).output()?;
        Ok(String::from_utf8_lossy(&o.stdout).lines().next().unwrap_or("").to_string())
    };
    for (dir, what) in [
        ("lib/systemd/system", 0),
        ("lib/tmpfiles.d", 1),
        ("lib/udev/rules.d", 2),
        ("share/polkit-1/actions", 3),
        ("share/polkit-1/rules.d", 3),
    ] {
        let Ok(rd) = fs::read_dir(usr.join(dir)) else { continue };
        for e in rd {
            let e = e?;
            let meta = e.path().symlink_metadata()?;
            if meta.is_dir() || is_whiteout(&meta) {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let by = owner(format!("/usr/{dir}/{name}"))?;
            match what {
                0 => drop(m.units.insert(name, by)),
                1 => m.tmpfiles.push(name),
                2 => drop(m.udev_rules.insert(name, by)),
                _ => drop(m.polkit.insert(name, by)),
            }
        }
    }
    if usr.join("lib/modules").exists() {
        eprintln!("warning: the layer contains kernel modules; the initramfs is not rebuilt");
    }
    Ok(())
}

fn skip_etc(rel: &str) -> bool {
    matches!(rel, "ld.so.cache" | ".pwd.lock" | ".updated" | "mtab" | "resolv.conf" | "machine-id")
        || (rel.ends_with('-') && MERGED.contains(&&rel[..rel.len() - 1]))
        || [".rpmnew", ".rpmorig", ".rpmsave"].iter().any(|s| rel.ends_with(s))
}

/// Split what happened to /etc into new entries (stored with the generation), added lines
/// in account databases, and everything else, which we refuse to apply behind the user's back.
fn collect_etc(l: &Layout, m: &mut Manifest) -> Result<()> {
    let out = l.work.join("etc");
    fs::create_dir_all(&out)?;
    let lines = l.work.join("lines");
    fs::create_dir_all(&lines)?;
    fs::set_permissions(&lines, fs::Permissions::from_mode(0o700))?;

    let prev: BTreeMap<String, EtcEntry> = read_json::<Job>(&l.work.join("job.json"))?
        .and_then(|j| j.previous)
        .map(|p| p.etc)
        .unwrap_or_default();

    let mut policy = false;
    for e in WalkDir::new(&l.etc_upper).min_depth(1).sort_by_file_name() {
        let e = e?;
        let rel = e.path().strip_prefix(&l.etc_upper)?.to_string_lossy().into_owned();
        let meta = e.path().symlink_metadata()?;
        if is_whiteout(&meta) || skip_etc(&rel) {
            continue;
        }
        let host = l.etc_host.join(&rel);
        // The policy store only makes sense as a whole, together with what the kernel loaded.
        if rel.starts_with("selinux/") {
            policy |= meta.is_file() && rel.contains("/policy/policy.");
            continue;
        }
        if MERGED.contains(&rel.as_str()) {
            let old = fs::read_to_string(&host).unwrap_or_default();
            let add = crate::etc::new_lines(&old, &fs::read_to_string(e.path())?);
            if !add.is_empty() {
                fs::write(lines.join(&rel), add)?;
            }
            continue;
        }
        // Present on the host for a reason other than the generation we are replacing?
        let foreign = exists(&host)
            && match prev.get(&rel) {
                Some(EtcEntry::Dir) => false,
                Some(p) => !crate::etc::matches(&host, p)?,
                None => true,
            };
        if foreign {
            if meta.is_file() && host.is_file() && sha256(e.path())? != sha256(&host)? {
                eprintln!("note: keeping existing /etc/{rel}");
            }
            continue;
        }
        let dst = out.join(&rel);
        fs::create_dir_all(dst.parent().unwrap())?;
        if !copy_node(e.path(), &dst)? {
            eprintln!("warning: /etc/{rel}: unsupported file type, skipped");
            continue;
        }
        m.etc.insert(rel, crate::etc::describe(&dst)?);
    }
    if policy {
        eprintln!("warning: the layer contains SELinux policy modules; they are not loaded");
    }
    // Repository files that were left in place and that rpm saw no need to write again.
    for (rel, was) in prev.iter().filter(|(r, _)| is_repo_config(r)) {
        if m.etc.contains_key(rel) {
            continue;
        }
        let now = Path::new("/etc").join(rel);
        let owned = Command::new("rpm").arg("-qf").arg(&now).output()?.status.success();
        if !owned || !crate::etc::matches(&l.etc_host.join(rel), was)? {
            continue;
        }
        let dst = out.join(rel);
        fs::create_dir_all(dst.parent().unwrap())?;
        if !exists(&dst) {
            copy_node(&now, &dst)?;
        }
        m.etc.insert(rel.clone(), crate::etc::describe(&dst)?);
    }
    Ok(())
}

/// Keep what packages created in /var; caches and logs of the build itself are dropped.
fn collect_var(l: &Layout) -> Result<()> {
    let out = l.work.join("var.new");
    fs::create_dir_all(&out)?;
    let skip = [
        "cache/dnf",
        "cache/libdnf5",
        "cache/ldconfig",
        "lib/dnf",
        "lib/rpm",
        "lib/rpm-state",
        "lib/rpm-sysext",
        "lib/systemd/catalog",
        "tmp",
        "roothome",
        "run",
        "lock",
    ];
    let mut it = WalkDir::new(&l.var).min_depth(1).sort_by_file_name().into_iter();
    while let Some(e) = it.next() {
        let e = e?;
        let rel = e.path().strip_prefix(&l.var)?.to_path_buf();
        let s = rel.to_string_lossy();
        if skip.contains(&s.as_ref()) {
            if e.file_type().is_dir() {
                it.skip_current_dir();
            }
            continue;
        }
        let log = s.starts_with("log/") && e.file_type().is_file();
        if log
            || e.path().symlink_metadata()?.file_type().is_symlink()
                && rel.components().count() == 1
        {
            continue;
        }
        copy_node(e.path(), &out.join(&rel))?;
    }
    Ok(())
}

fn write_image(l: &Layout, work: &Path, build: &str) -> Result<()> {
    let usr = l.image.join("usr");
    let rel = usr.join("lib/extension-release.d");
    for d in [usr.join("lib"), rel.clone()] {
        if !d.exists() {
            fs::create_dir(&d)?;
            fs::set_permissions(&d, fs::Permissions::from_mode(0o755))?;
        }
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86-64",
        "aarch64" => "arm64",
        o => o,
    };
    // Matching against the exact image is done by `boot-select`; this is the second line of
    // defence for major version bumps.
    fs::write(
        rel.join(format!("extension-release.{EXT}")),
        format!(
            "ID={}\nVERSION_ID={}\nARCHITECTURE={arch}\nEXTENSION_RELOAD_MANAGER=1\nRPM_SYSEXT_BUILD={build}\n",
            os_release("ID").context("no ID in os-release")?,
            os_release("VERSION_ID").unwrap_or_default(),
        ),
    )?;
    let opt = l.image.join("opt");
    if opt.exists() && fs::read_dir(&opt)?.next().is_none() {
        fs::remove_dir(&opt)?;
    }
    // Whiteouts and opaque markers are what makes removals work; the rest is bookkeeping
    // that refers to this particular mount.
    for e in WalkDir::new(&l.image) {
        let e = e?;
        for x in ["origin", "impure", "nlink", "uuid", "upper"] {
            let _ = xattr::remove(e.path(), format!("trusted.overlay.{x}"));
        }
    }
    // The host's contexts: types from modules in the layer are unknown to the running kernel.
    let fc = l.etc_host.join("selinux/targeted/contexts/files/file_contexts");
    if fc.exists() && Path::new("/sys/fs/selinux/enforce").exists() {
        // overlayfs hard-links all whiteouts to one inode, which setfiles cannot label.
        let whiteouts: Vec<_> = WalkDir::new(&l.image)
            .into_iter()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().symlink_metadata().is_ok_and(|m| is_whiteout(&m)))
            .map(|e| e.into_path())
            .collect();
        for w in &whiteouts {
            fs::remove_file(w)?;
        }
        run(Command::new("setfiles").arg("-F").arg("-r").arg(&l.image).arg(&fc).arg(&l.image))?;
        for w in &whiteouts {
            use nix::sys::stat::{mknod, Mode, SFlag};
            mknod(w, SFlag::S_IFCHR, Mode::empty(), 0)
                .with_context(|| format!("hiding {}", w.display()))?;
        }
    }
    run(Command::new("mkfs.erofs")
        .args(["--quiet", "-zlz4"])
        .arg(work.join("layer.raw"))
        .arg(&l.image)
        .stdout(std::process::Stdio::null()))
}
