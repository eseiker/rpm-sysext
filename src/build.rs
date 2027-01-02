//! Builds a generation. Runs in a child process because it rearranges its own mounts.
use crate::db::{self, check_locked, Database, Pkgs};
use crate::next::NextImage;
use crate::platform::{self, Platform, Repos};
use crate::sandbox::{self, Image, Layout};
use crate::solver::{self, Options, Solver};
use crate::state::*;
use crate::util::*;
use anyhow::{Context, Result};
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
    /// Build for this image instead of the running one.
    pub next: Option<NextImage>,
}

impl Job {
    pub fn options(&self) -> Options {
        Options {
            refresh: self.refresh,
            cache_only: self.cache_only,
            extra: self.request.solver_options.clone(),
        }
    }
}

/// Files whose lines are merged by key instead of being replaced.
pub const MERGED: &[&str] = &["passwd", "group", "shadow", "gshadow", "subuid", "subgid", "shells"];

pub fn main(work: &Path) -> Result<()> {
    let job: Job = read_json(&work.join("job.json"))?.context("missing job")?;
    sandbox::enter_private_mounts()?;
    sandbox::reveal_base()?;
    sandbox::assert_usr_locked()?;
    // Out of sight once /var is replaced.
    if let Some(p) = &job.previous {
        let (from, to) = (gen_dir(p.id).join("etc"), work.join("etc.prev"));
        fs::create_dir_all(&to)?;
        if from.is_dir() {
            sandbox::bind(&from, &to)?;
        }
    }
    let image = match &job.next {
        Some(n) => n.open(work)?,
        None => Image::booted(&work.join("booted"))?,
    };
    let base_id = sandbox::base_id(&image)?;
    let platform = Platform::load(&image, job.next.is_some())?;
    platform.sets.iter().try_for_each(|s| s.keep_records(work))?;
    let (db, solver) = (db::host()?, solver::host()?);
    let l = sandbox::setup(work, solver.caches(), &image)?;
    db.stage(&image, &l)?;

    if let Some(prev) = &job.previous {
        forget_previous_etc(prev, solver)?;
    }

    let before = db.installed()?;
    let r = &job.request;
    let o = job.options();
    fs::create_dir_all(solver::CONFIG)?;
    solver.prepare(&o, &base_id).context("setting up the package manager")?;
    // What the image has by itself is not installed again.
    let in_image = |name: &String| db.provides(name);
    let packages = r.packages.iter().map(|p| (p.clone(), p.clone()));
    let local =
        r.local.iter().map(|(name, f)| (name.clone(), format!("/var/lib/{}/local/{f}", tool())));
    let (mut there, mut missing): (Vec<_>, Vec<_>) =
        packages.chain(local).partition(|(name, _)| in_image(name));
    let provided =
        |v: &[String]| -> Vec<String> { v.iter().filter(|p| db.provides(p)).cloned().collect() };
    let (files, names): (Vec<_>, Vec<_>) =
        r.override_replace.iter().cloned().partition(|s| s.starts_with('/'));
    let specs = |v: &[(String, String)]| v.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>();

    let sets = platform.sets(db);
    sets.iter().try_for_each(|s| s.write_records(work, db))?;
    let mut repos = Repos::new(&platform, solver);
    // An image update may have dropped the package on its own.
    let remove = provided(&r.override_remove);
    let at_once = match r.override_replace.is_empty() {
        true => {
            let specs = specs(&missing);
            platform::install_at_once(&sets, &remove, &specs, &job, db, solver, &mut repos)?
        }
        false => None,
    };
    let done = at_once.is_some();
    let notes = match at_once {
        Some(notes) => notes,
        None => platform::install_in_steps(&sets, &job, db, solver, &mut repos)
            .context("packages for the platform")?,
    };
    let o = repos.options(&o);
    // At this point, this may also be something that the packages for the platform need.
    let remove = provided(&r.override_remove);
    if !remove.is_empty() {
        solver.remove(&o, &remove)?;
    } else if done {
        missing.clear();
    }
    if !names.is_empty() {
        solver.update(&o, &names)?;
    }
    if !files.is_empty() {
        solver.replace(&o, &files)?;
    }
    // A package can be removed from the image and requested for the layer.
    missing.extend(there.iter().cloned());
    missing.retain(|(name, _)| !in_image(name));
    there.retain(|(name, _)| in_image(name));
    if !missing.is_empty() {
        let locked = db.installed()?;
        solver.install(&o, &specs(&missing), &locked)?;
        check_locked(&locked, db)?;
    }
    repos.clear();
    let inactive = there.into_iter().map(|(_, s)| s.rsplit("/local/").next().unwrap_or(&s).into());
    let after = db.installed()?;
    let packages = diff(&before, &after);
    let mut m = Manifest {
        base_id,
        base_name: os_release("PRETTY_NAME").unwrap_or_default(),
        request: r.clone(),
        created: chrono::Utc::now().timestamp(),
        build: fs::read_to_string("/proc/sys/kernel/random/uuid")?.trim().into(),
        inactive: inactive.collect(),
        notes,
        platform,
        ..Default::default()
    };
    scan_usr(&l, &mut m, db)?;
    collect_etc(&l, &mut m, db, solver)?;
    collect_var(&l, &[solver.caches(), solver.private_var(), db.private_var()].concat())?;
    m.packages = packages;
    write_image(&l, work, &m.build)?;
    write_json(&work.join("manifest.json"), &m)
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

/// Start from an /etc without the files of the running generation, so that the result does
/// not depend on what was installed before. Files the user has edited are theirs and stay.
///
/// Repository definitions stay: with a layered `epel-release`, the packages requested next to
/// it can only be found through the files it installed.
fn forget_previous_etc(prev: &Manifest, solver: &dyn Solver) -> Result<()> {
    for (rel, e) in prev.etc.iter().rev().filter(|(r, _)| !solver.is_repo_config(r)) {
        let p = Path::new("/etc").join(rel);
        if *e == EtcEntry::Dir {
            let _ = fs::remove_dir(&p);
        } else if crate::etc::matches(&p, e)? {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

fn scan_usr(l: &Layout, m: &mut Manifest, db: &dyn Database) -> Result<()> {
    let usr = l.image.join("usr");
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
            // Tells later whether the file changed.
            let by = db.owner(&Path::new("/usr").join(dir).join(&name))?.unwrap_or_default();
            match what {
                0 => drop(m.units.insert(name, by)),
                1 => m.tmpfiles.push(name),
                2 => drop(m.udev_rules.insert(name, by)),
                _ => drop(m.polkit.insert(name, by)),
            }
        }
    }
    if let Ok(rd) = fs::read_dir(usr.join("lib/modules")) {
        // The boot loader never sees what a layer has, so these would only make it large.
        for e in rd {
            let _ = fs::remove_file(e?.path().join("initramfs.img"));
        }
        eprintln!("warning: the layer contains kernel modules; the initramfs is not rebuilt");
    }
    Ok(())
}

fn skip_etc(rel: &str, db: &dyn Database) -> bool {
    matches!(rel, "ld.so.cache" | ".pwd.lock" | ".updated" | "mtab" | "resolv.conf" | "machine-id")
        || (rel.ends_with('-') && MERGED.contains(&&rel[..rel.len() - 1]))
        || db.is_leftover(rel)
}

/// Split what happened to /etc into new entries (stored with the generation), added lines
/// in account databases, and everything else, which we refuse to apply behind the user's back.
fn collect_etc(l: &Layout, m: &mut Manifest, db: &dyn Database, solver: &dyn Solver) -> Result<()> {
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
        if is_whiteout(&meta) || skip_etc(&rel, db) {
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
        // Present on the host for a reason other than the generation we are replacing? A file
        // of ours that was edited does not count: it stays on record, so that it does not come
        // back when it is deleted one day.
        if exists(&host) && !prev.contains_key(&rel) {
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
    // Edited files keep the package manager from writing its own version in their place.
    for (rel, _) in prev.iter().filter(|(_, e)| matches!(e, EtcEntry::File { .. })) {
        let now = Path::new("/etc").join(rel);
        if m.etc.contains_key(rel) || !exists(&now) || db.owner(&now)?.is_none() {
            continue;
        }
        let new = db.copies().0.iter().map(|s| Path::new("/etc").join(format!("{rel}{s}")));
        let own = new.chain([l.work.join("etc.prev").join(rel)]).find(|p| exists(p));
        let dst = out.join(rel);
        if let Some(own) = own.filter(|_| !exists(&dst)) {
            fs::create_dir_all(dst.parent().unwrap())?;
            copy_node(&own, &dst)?;
            m.etc.insert(rel.clone(), crate::etc::describe(&dst)?);
        }
    }
    if policy {
        eprintln!("warning: the layer contains SELinux policy modules; they are not loaded");
    }
    // Repository files that were left in place and that the transaction saw no need to write again.
    for (rel, was) in prev.iter().filter(|(r, _)| solver.is_repo_config(r)) {
        if m.etc.contains_key(rel) {
            continue;
        }
        let now = Path::new("/etc").join(rel);
        let owned = db.owner(&now)?.is_some();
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
fn collect_var(l: &Layout, private: &[&str]) -> Result<()> {
    let out = l.work.join("var.new");
    fs::create_dir_all(&out)?;
    let own = format!("lib/{}", tool());
    let skip =
        ["cache/ldconfig", own.as_str(), "lib/systemd/catalog", "tmp", "roothome", "run", "lock"];
    let mut it = WalkDir::new(&l.var).min_depth(1).sort_by_file_name().into_iter();
    while let Some(e) = it.next() {
        let e = e?;
        let rel = e.path().strip_prefix(&l.var)?.to_path_buf();
        let s = rel.to_string_lossy();
        if skip.iter().chain(private).any(|p| *p == s) {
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
    // Rolling distributions may not have one.
    let version = os_release("VERSION_ID").map(|v| format!("VERSION_ID={v}\n")).unwrap_or_default();
    // Matching against the exact image is done by `boot-select`; this is the second line of
    // defence for major version bumps.
    fs::write(
        rel.join(format!("extension-release.{}", tool())),
        format!(
            "ID={}\n{version}ARCHITECTURE={arch}\nEXTENSION_RELOAD_MANAGER=1\n{}{build}\n",
            os_release("ID").context("no ID in os-release")?,
            build_key(),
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
    // Not the ones in the sandbox: types from modules in the layer are unknown to the kernel.
    let fc = &l.file_contexts;
    if fc.exists() && selinux() {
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
        run(Command::new("setfiles").arg("-F").arg("-r").arg(&l.image).arg(fc).arg(&l.image))?;
        for w in &whiteouts {
            use nix::sys::stat::{mknod, Mode, SFlag};
            mknod(w, SFlag::S_IFCHR, Mode::empty(), 0)
                .with_context(|| format!("hiding {}", w.display()))?;
        }
    }
    if !["/usr/bin/mkfs.erofs", "/usr/sbin/mkfs.erofs"].iter().any(|p| Path::new(p).exists()) {
        return Ok(()); // The directory itself becomes the layer.
    }
    // By default blocks are as large as the pages of this kernel, and one with smaller pages could
    // not mount that.
    let mut c = Command::new("mkfs.erofs");
    c.args(["--quiet", "-zlz4", "-b4096"]).arg(work.join("layer.raw")).arg(&l.image);
    c.stdout(std::process::Stdio::null());
    run_step("Writing the layer", c)
}
