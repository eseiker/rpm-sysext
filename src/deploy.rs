//! Making a generation current: /etc transition, merging, and nudging running services.
use crate::next::NextImage;
use crate::platform::Platform;
use crate::sandbox::Image;
use crate::state::*;
use crate::util::*;
use crate::{etc, sandbox};
use anyhow::{bail, Context, Result};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

fn boot_flag() -> PathBuf {
    Path::new("/run").join(tool()).join("stale")
}

/// This program, even after its file has been replaced by an update.
pub const SELF: &str = "/proc/self/exe";

/// The copy that the package brings along, in the layer or in the base image.
fn packaged() -> PathBuf {
    Path::new("/usr/libexec").join(tool())
}

/// What an image says about the layers for it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Base {
    pub id: String,
    pub platform: Platform,
}

/// Ask a child in its own mount namespace, since an extension may be merged right now.
pub fn base(next: Option<&NextImage>) -> Result<Base> {
    let next = serde_json::to_string(&next)?;
    let text = output(Command::new(SELF).args(["internal", "base", &next]))?;
    serde_json::from_str(&text).context("identifying the base image")
}

pub fn print_base(next: &str) -> Result<()> {
    sandbox::enter_private_mounts()?;
    sandbox::reveal_base()?;
    let next: Option<NextImage> = serde_json::from_str(next)?;
    let image = match &next {
        None => {
            // Not in /var, which this must work without in early boot.
            Image::booted(&Path::new("/run").join(tool()).join("booted"))?
        }
        Some(n) => {
            let work = root("work");
            fs::create_dir_all(&work)?;
            n.open(&work)?
        }
    };
    let base =
        Base { id: sandbox::base_id(&image)?, platform: Platform::load(&image, next.is_some())? };
    println!("{}", serde_json::to_string(&base)?);
    Ok(())
}

/// Put the layer where systemd-sysext looks for extensions.
fn point_to(id: Option<u64>) -> Result<()> {
    let dir = Path::new(EXTENSIONS);
    fs::create_dir_all(dir)?;
    let (image, tree) = (dir.join(format!("{}.raw", tool())), dir.join(tool()));
    let target = id.map(layer);
    let link = match &target {
        Some(t) if t.extension().is_some() => Some(&image),
        Some(_) => Some(&tree),
        None => None,
    };
    for l in [&image, &tree] {
        if Some(l) != link && exists(l) {
            fs::remove_file(l)?;
        }
    }
    if let (Some(link), Some(target)) = (link, target) {
        let tmp = dir.join(format!(".{}.new", tool()));
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp)?;
        fs::rename(&tmp, link)?;
    }
    Ok(())
}

/// Can what is merged change right now without losing something?
pub fn check_live() -> Result<()> {
    if session_flag().exists() {
        bail!(
            "/usr is writable (`{0} usroverlay`), and what was changed there would be lost. Use \
             --staged, or `{0} usroverlay --end` first",
            tool()
        );
    }
    if sandbox::usr_overlay()? {
        bail!(
            "a transient overlay (bootc usr-overlay) is on /usr, and merging would fail or hide it. \
             Reboot to drop it, or use --staged"
        );
    }
    Ok(())
}

/// Switch to generation `id` (or to none). With `live`, also merge it now.
pub fn switch(id: Option<u64>, live: bool) -> Result<()> {
    if live {
        check_live()?;
    }
    let mut st = State::load()?;
    // Not necessarily the merged one, see `--staged` and image rollbacks.
    let old = st.etc_manifest()?;
    let merged = merged_generation()?;
    let new = id.map(load_generation).transpose()?;

    if live {
        // Units that disappear must stop while their files still exist.
        let keep: BTreeSet<_> = new.iter().flat_map(|m| m.units.keys()).collect();
        let gone: Vec<_> = merged
            .iter()
            .flat_map(|m| m.units.keys())
            .filter(|u| !keep.contains(u) && !u.contains('@'))
            .collect();
        if !gone.is_empty() {
            try_run("systemctl", std::iter::once("stop").chain(gone.iter().map(|s| s.as_str())));
        }
    }

    let before = st.clone();
    put_in_place(&mut st, id, old.as_ref(), new.as_ref())?;
    if live {
        if let Err(e) = refresh() {
            return Err(go_back(before, new.as_ref(), old.as_ref(), merged.as_ref(), e));
        }
        merged_now(merged.as_ref(), new.as_ref())?;
        follow_package();
    }
    not_stale();
    Ok(())
}

/// Everything that makes a generation the current one, except merging it.
fn put_in_place(
    st: &mut State,
    id: Option<u64>,
    old: Option<&Manifest>,
    new: Option<&Manifest>,
) -> Result<()> {
    let mut created = etc::transition(Path::new("/etc"), old, new)?;
    if let Some(m) = new {
        etc::merge_lines(m.id)?;
        created.extend(etc::populate_var(m.id, old.map(|o| o.id))?);
    }
    restorecon(&created);
    mark_etc(new)?;
    point_to(id)?;
    st.current = id;
    if st.prepared.as_ref().map(|p| p.id) == id {
        st.prepared = None;
    }
    st.save()
}

/// After merging failed: systemd-sysext takes the old layer off before it knows whether the new
/// one works, so there is none now.
fn go_back(
    mut st: State,
    failed: Option<&Manifest>,
    old: Option<&Manifest>,
    merged: Option<&Manifest>,
    why: anyhow::Error,
) -> anyhow::Error {
    let id = st.current;
    let undo = put_in_place(&mut st, id, failed, old).and_then(|()| {
        // `current` may have been waiting for a reboot, and what was merged is what has to return.
        point_to(merged.map(|m| m.id))?;
        let again = refresh();
        point_to(id)?;
        again
    });
    match undo.and_then(|()| merged.map_or(Ok(()), start_units)) {
        Ok(()) => why.context("nothing changed, what was there before is back"),
        Err(e) => why.context(format!(
            "no layer is merged now, and the one from before did not come back either ({e:#}); \
             it is used again from the next boot"
        )),
    }
}

/// systemd-sysext keeps what is mounted below /usr, but loses it when merging fails. psboot's
/// kernel bundle has its modules there, and without them no driver loads any more.
fn remount_modules() {
    let Ok(release) = fs::read_to_string("/proc/sys/kernel/osrelease") else { return };
    let service = "psboot-kernel.service";
    let active = || Command::new("systemctl").args(["is-active", "--quiet", service]).status();
    if !Path::new("/usr/lib/modules").join(release.trim()).exists()
        && active().is_ok_and(|s| s.success())
    {
        try_run("systemctl", ["restart", service]);
    }
}

/// Exists while /usr is writable because of `usroverlay`.
fn session_flag() -> PathBuf {
    Path::new("/run").join(tool()).join("usroverlay")
}

/// Like `bootc usr-overlay`, which would need one overlay more than the kernel can stack.
pub fn usroverlay(end: bool) -> Result<()> {
    let flag = session_flag();
    if end {
        if !flag.exists() {
            bail!("/usr is not writable");
        }
        refresh()?;
        fs::remove_file(&flag)?;
        println!("/usr is read-only again.");
        return Ok(());
    }
    if flag.exists() || sandbox::usr_overlay()? {
        bail!("/usr is writable already");
    }
    let mut mutable = Command::new("systemd-sysext");
    if let Err(e) = run(mutable.args(["refresh", "--mutable=ephemeral"])) {
        remount_modules();
        refresh()?;
        return Err(e);
    }
    fs::create_dir_all(flag.parent().unwrap())?;
    fs::write(&flag, "")?;
    println!(
        "/usr is writable. Changes are gone after a reboot or `{} usroverlay --end`; those to \
         /etc and /var stay.",
        tool()
    );
    Ok(())
}

/// Reload, not restart: that swaps the merged tree in one step. With a restart, systemd
/// re-reads units while they are gone and running sockets from the layer lose their fds.
fn refresh() -> Result<()> {
    let _ = mount_layer();
    let merged =
        run(Command::new("systemctl").args(["reload-or-restart", "systemd-sysext.service"]))
            .context("merging extensions")
            .inspect_err(|_| remount_modules());
    unmount_layer();
    merged
}

fn mounted_layer() -> PathBuf {
    Path::new("/run/extensions").join(tool())
}

/// systemd puts an image on a loop device, which GNOME Disks and `lsblk` then show. Since Linux
/// 6.12 EROFS needs none, so offer the mounted image while extensions are merged. The merged tree
/// keeps it afterwards. If this fails, systemd takes the image itself.
fn mount_layer() -> Result<()> {
    unmount_layer();
    let image = fs::canonicalize(Path::new(EXTENSIONS).join(format!("{}.raw", tool())))?;
    let id = image.parent().and_then(Path::file_name).context("not a generation")?;
    let dir = mounts().join(id).join(tool());
    fs::create_dir_all(&dir)?;
    let flags = MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV;
    mount(Some(&image), &dir, Some("erofs"), flags, None::<&str>)?;
    // Not if we have mounts of our own, which systemd does not see.
    if !Path::new("/proc/1/root").join(dir.strip_prefix("/")?).join("usr").exists() {
        bail!("not visible to systemd");
    }
    let link = mounted_layer();
    fs::create_dir_all(link.parent().unwrap())?;
    Ok(std::os::unix::fs::symlink(dir, link)?)
}

fn unmount_layer() {
    let _ = fs::remove_file(mounted_layer());
    for e in fs::read_dir(mounts()).into_iter().flatten().flatten() {
        let dir = e.path().join(tool());
        let _ = umount2(&dir, MntFlags::MNT_DETACH);
        let _ = fs::remove_dir(&dir);
        let _ = fs::remove_dir(e.path());
    }
}

fn mounts() -> PathBuf {
    Path::new("/run").join(tool()).join("mounts")
}

/// Tell the running system about it.
fn merged_now(old: Option<&Manifest>, new: Option<&Manifest>) -> Result<()> {
    crate::db::host()?.expose(new.is_some())?;
    try_run("systemctl", ["daemon-reload"]);
    try_run("ldconfig", ["-X"]);
    let differs = |f: fn(&Manifest) -> &std::collections::BTreeMap<String, String>| {
        old.map(f).filter(|m| !m.is_empty()) != new.map(f).filter(|m| !m.is_empty())
    };
    if differs(|m| &m.udev_rules) {
        try_run("udevadm", ["control", "--reload"]);
        try_run("udevadm", ["trigger"]);
    }
    if differs(|m| &m.polkit) {
        try_run("systemctl", ["try-restart", "polkit.service"]);
    }
    try_run(
        "busctl",
        [
            "call",
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "ReloadConfig",
        ],
    );
    let Some(new) = new else { return Ok(()) };
    create_tmpfiles(new);
    // Same package, same binary: leave it running.
    let updated: Vec<&str> = new
        .units
        .iter()
        .filter(|(u, p)| old.and_then(|o| o.units.get(*u)).is_some_and(|q| q != *p))
        .map(|(u, _)| u.as_str())
        .filter(|u| !u.contains('@'))
        .collect();
    // A socket refuses to restart while its service runs. The service comes back when something
    // connects, or below if it is enabled.
    let behind_socket = |u: &&str| {
        u.strip_suffix(".service")
            .is_some_and(|n| updated.contains(&format!("{n}.socket").as_str()))
    };
    let (services, others): (Vec<_>, Vec<_>) = updated.iter().copied().partition(behind_socket);
    for (verb, units) in [("stop", services), ("try-restart", others)] {
        if !units.is_empty() {
            try_run("systemctl", std::iter::once(verb).chain(units));
        }
    }
    start_units(new)
}

fn create_tmpfiles(m: &Manifest) {
    if !m.tmpfiles.is_empty() {
        let files = m.tmpfiles.iter().map(|s| s.as_str());
        try_run("systemd-tmpfiles", std::iter::once("--create").chain(files));
    }
}

/// systemd computed its boot transaction before the layer was merged, so units that are
/// enabled in /etc but live in the layer have to be started explicitly.
fn start_units(m: &Manifest) -> Result<()> {
    let default = output(Command::new("systemctl").arg("get-default")).unwrap_or_default();
    let mut targets = vec![
        "sysinit",
        "basic",
        "sockets",
        "timers",
        "paths",
        "local-fs",
        "network",
        "network-online",
        "multi-user",
        "default",
    ];
    if default.trim() == "graphical.target" {
        targets.push("graphical");
    }
    let mut start = BTreeSet::new();
    for t in targets {
        for base in ["/etc/systemd/system", "/usr/lib/systemd/system"] {
            for kind in ["wants", "requires"] {
                let Ok(rd) = fs::read_dir(format!("{base}/{t}.target.{kind}")) else { continue };
                for e in rd {
                    let n = e?.file_name().to_string_lossy().into_owned();
                    let template = match (n.split_once('@'), n.rsplit_once('.')) {
                        (Some((p, _)), Some((_, ext))) => format!("{p}@.{ext}"),
                        _ => n.clone(),
                    };
                    if m.units.contains_key(&template) {
                        start.insert(n);
                    }
                }
            }
        }
    }
    if !start.is_empty() {
        // A socket refuses to start once its service runs. Queued first, it also goes first.
        let (sockets, others): (Vec<_>, Vec<_>) =
            start.iter().partition(|u| u.ends_with(".socket"));
        let units = sockets.into_iter().chain(others).map(|s| s.as_str());
        try_run("systemctl", ["start", "--no-block"].into_iter().chain(units));
    }
    Ok(())
}

/// Early boot, before systemd-sysext: only offer a layer built for exactly this image.
/// After an image update or rollback this may be another generation, or none.
pub fn boot_select() -> Result<()> {
    let st = State::load()?;
    let base = base(None)?;
    let request = Request::load()?;
    let wanted = !request.is_empty() || !base.platform.is_empty();
    let mut gens = generations()?;
    gens.retain(|m| m.base_id == base.id);
    let fits = |m: &&Manifest| m.request == request && m.platform == base.platform;
    let exact = gens.iter().filter(fits).find(|m| Some(m.id) == st.current);
    let exact = exact.or_else(|| gens.iter().find(fits));
    // The request may have changed since this image last ran. Until the layer is rebuilt, the
    // latest one that fits the image beats having none.
    let pick = if wanted { exact.or(gens.first()) } else { None };
    let id = pick.map(|m| m.id);

    if id != st.current {
        println!(
            "using generation {} for base image {}",
            id.map_or("-".into(), |i| i.to_string()),
            base.id
        );
    }
    if pick.is_none() && wanted {
        // Leave /etc alone, the rebuild takes it from here.
        point_to(None)?;
    } else if let Err(e) = switch(id, false) {
        // Nothing is running yet, so /etc can follow before anything reads it. If that fails,
        // a layer with incomplete configuration is still better than none.
        eprintln!("updating /etc failed: {e:#}");
        point_to(id)?;
    }
    crate::db::host()?.expose(id.is_some())?;
    // Last, because `switch` clears it.
    if exact.is_none() && wanted {
        still_stale()?;
        println!(
            "no layer with the wanted packages for base image {}; building one later",
            base.id
        );
    }
    let _ = mount_layer();
    Ok(())
}

pub fn boot_units() -> Result<()> {
    unmount_layer();
    remount_modules();
    if let Some(m) = merged_generation()? {
        if !m.udev_rules.is_empty() {
            try_run("udevadm", ["control", "--reload"]);
            try_run("udevadm", ["trigger"]);
        }
        create_tmpfiles(&m);
        start_units(&m)?;
    }
    follow_package();
    if is_stale() {
        try_run("systemctl", ["start".into(), "--no-block".into(), unit("rebuild.service")]);
    }
    Ok(())
}

/// A layer that is late may bring other versions of what the login screen already uses, such as
/// the graphics drivers. As long as nobody has logged in, starting that again does not hurt.
pub fn renew_login_screen() -> Result<()> {
    let loginctl = |args: &[&str]| output(Command::new("loginctl").args(args));
    if !merged_generation()?.is_some_and(|m| !m.packages.changed.is_empty()) {
        return Ok(());
    }
    for line in loginctl(&["list-sessions", "--no-legend"])?.lines() {
        let Some(id) = line.split_whitespace().next() else { continue };
        let get = |p| loginctl(&["show-session", id, "--value", "-p", p]).unwrap_or_default();
        if get("Class").starts_with("user") && !get("Seat").trim().is_empty() {
            println!("Log out and in again to use the new layer everywhere.");
            return Ok(());
        }
    }
    try_run("systemctl", ["try-restart", "display-manager.service"]);
    Ok(())
}

/// The layer that is wanted is still to be built.
pub fn still_stale() -> Result<()> {
    fs::create_dir_all(boot_flag().parent().unwrap())?;
    Ok(fs::write(boot_flag(), "")?)
}

/// The layer is what it should be, or there should be none.
pub fn not_stale() {
    let _ = fs::remove_file(boot_flag());
}

pub fn is_stale() -> bool {
    boot_flag().exists()
}

/// Early boot needs this program before any layer is merged, so it runs from /var. When the
/// packaged copy is newer, have it take over. Failing to do so is not worth failing for.
pub fn follow_package() {
    let bin = root("bin").join(tool());
    let (Ok(new), Ok(old)) = (fs::read(packaged()), fs::read(&bin)) else { return };
    let Ok(text) = output(Command::new(packaged()).arg("--version")) else { return };
    let version = text.trim().rsplit(' ').next().unwrap_or_default();
    if new == old || !at_least(version, env!("CARGO_PKG_VERSION")) {
        return;
    }
    println!("Updating {} itself to the packaged {version}.", tool());
    try_run(&packaged().to_string_lossy(), ["internal", "take-over"]);
}

/// Older packages stay out: they come back with old generations and base images.
fn at_least(version: &str, than: &str) -> bool {
    let parse = |v: &str| v.split('.').map(|n| n.parse().ok()).collect::<Option<Vec<u64>>>();
    parse(version).is_some_and(|v| Some(v) >= parse(than))
}

/// Install this binary where early boot can run it, and put it on PATH through a tiny
/// extension of its own that does not depend on the base image version.
pub fn self_install() -> Result<()> {
    if fs::File::create("/etc/.sysext-probe").is_err() {
        bail!("/etc is not writable");
    }
    fs::remove_file("/etc/.sysext-probe")?;
    take_over()?;
    refresh()?;
    println!("Installed. `{}` is now on PATH and layers are restored at boot.", tool());
    Ok(())
}

/// Everything `self_install` does except merging the extension.
pub fn take_over() -> Result<()> {
    let bin = root("bin").join(tool());
    fs::create_dir_all(bin.parent().unwrap())?;
    let me = std::env::current_exe()?;
    if me != bin {
        let tmp = root("bin/.new");
        fs::copy(&me, &tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, &bin)?;
    }
    let selinux = selinux();
    if selinux {
        xattr::set(&bin, sandbox::LABEL, b"system_u:object_r:bin_t:s0\0")?;
    }
    let ext = cli_extension();
    let rel = ext.join("usr/lib/extension-release.d");
    fs::create_dir_all(&rel)?;
    fs::create_dir_all(ext.join("usr/bin"))?;
    fs::write(rel.join(format!("extension-release.{}-cli", tool())), "ID=_any\n")?;
    let l = ext.join("usr/bin").join(tool());
    if !exists(&l) {
        std::os::unix::fs::symlink(&bin, &l)?;
    }
    if selinux && Path::new(FILE_CONTEXTS).exists() {
        run(Command::new("setfiles").args(["-F", "-r"]).arg(&ext).arg(FILE_CONTEXTS).arg(&ext))?;
    }
    let mut files = Vec::new();
    for (name, text) in UNITS {
        let p = format!("/etc/systemd/system/{}-{name}", tool());
        fs::write(&p, text.replace("@TOOL@", tool()))?;
        files.push(p);
    }
    let rules = udev_rules();
    fs::create_dir_all(rules.parent().unwrap())?;
    fs::write(&rules, include_str!("../units/udisks.rules").replace("@TOOL@", tool()))?;
    files.push(rules.to_string_lossy().into_owned());
    restorecon(&files);
    reload_loop_rules();
    run(Command::new("systemctl").arg("daemon-reload"))?;
    run(Command::new("systemctl")
        .args(["enable", "--quiet", "systemd-sysext.service"])
        .args(ENABLED.map(unit)))?;
    run(Command::new("systemctl").arg("start").args(RUNNING.map(unit)))
}

fn udev_rules() -> PathBuf {
    format!("/etc/udev/rules.d/90-{}.rules", tool()).into()
}

fn reload_loop_rules() {
    try_run("udevadm", ["control", "--reload"]);
    try_run("udevadm", ["trigger", "--subsystem-match=block", "--sysname-match=loop*"]);
}

const UNITS: [(&str, &str); 6] = [
    ("select.service", include_str!("../units/select.service")),
    ("units.service", include_str!("../units/units.service")),
    ("rebuild.service", include_str!("../units/rebuild.service")),
    ("prepare.service", include_str!("../units/prepare.service")),
    ("prepare.path", include_str!("../units/prepare.path")),
    ("finish.service", include_str!("../units/finish.service")),
];
const ENABLED: [&str; 4] = ["select.service", "units.service", "prepare.path", "finish.service"];
/// The enabled ones that also matter before the next boot.
const RUNNING: [&str; 2] = ["prepare.path", "finish.service"];

/// One of our own units.
pub fn unit(name: &str) -> String {
    format!("{}-{name}", tool())
}

pub fn is_preparing() -> bool {
    let state = Command::new("systemctl").args(["is-active", &unit("prepare.service")]).output();
    state.is_ok_and(|o| o.stdout.trim_ascii() == b"activating")
}

pub fn self_uninstall() -> Result<()> {
    switch(None, true)?;
    Request::default().save()?;
    try_run("systemctl", ["disable".to_string()].into_iter().chain(ENABLED.map(unit)));
    try_run("systemctl", ["stop".to_string()].into_iter().chain(RUNNING.map(unit)));
    for (name, _) in UNITS {
        let _ = fs::remove_file(format!("/etc/systemd/system/{}", unit(name)));
    }
    let _ = fs::remove_dir_all(cli_extension());
    refresh()?;
    let _ = fs::remove_file(udev_rules());
    reload_loop_rules();
    try_run("systemctl", ["daemon-reload"]);
    fs::remove_dir_all(root(""))?;
    println!("Removed.");
    Ok(())
}

/// Puts the program on PATH. An extension of its own, for any version of the base image.
fn cli_extension() -> PathBuf {
    Path::new(EXTENSIONS).join(format!("{}-cli", tool()))
}

#[cfg(test)]
mod tests {
    use super::at_least;

    #[test]
    fn versions() {
        assert!(at_least("0.10.0", "0.9.1") && at_least("1.0.0", "1.0.0"));
        assert!(!at_least("0.4.9", "0.5.0") && !at_least("", "0.1.0"));
    }
}
