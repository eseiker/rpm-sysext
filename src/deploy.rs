//! Making a generation current: /etc transition, merging, and nudging running services.
use crate::next::NextImage;
use crate::state::*;
use crate::util::*;
use crate::{etc, sandbox};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const BOOT_FLAG: &str = "/run/rpm-sysext/stale";

/// This program, even after its file has been replaced by an update.
pub const SELF: &str = "/proc/self/exe";

/// The copy that the package brings along, in the layer or in the base image.
const PACKAGED: &str = "/usr/libexec/rpm-sysext";

/// Ask a child in its own mount namespace, since an extension may be merged right now.
pub fn base_id(next: Option<&NextImage>) -> Result<String> {
    let next = serde_json::to_string(&next)?;
    Ok(output(Command::new(SELF).args(["internal", "base-id", &next]))?.trim().to_string())
}

pub fn print_base_id(next: &str) -> Result<()> {
    sandbox::enter_private_mounts()?;
    match serde_json::from_str::<Option<NextImage>>(next)? {
        None => sandbox::reveal_base()?,
        Some(n) => {
            let work = root("work");
            fs::create_dir_all(&work)?;
            sandbox::use_usr_of(&n.mount(&work)?)?;
        }
    }
    println!("{}", sandbox::base_id()?);
    Ok(())
}

/// Put the layer where systemd-sysext looks for extensions.
fn point_to(id: Option<u64>) -> Result<()> {
    let dir = Path::new(EXTENSIONS);
    fs::create_dir_all(dir)?;
    let (image, tree) = (dir.join(format!("{EXT}.raw")), dir.join(EXT));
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
        let tmp = dir.join(format!(".{EXT}.new"));
        let _ = fs::remove_file(&tmp);
        std::os::unix::fs::symlink(target, &tmp)?;
        fs::rename(&tmp, link)?;
    }
    Ok(())
}

/// Switch to generation `id` (or to none). With `live`, also merge it now.
pub fn switch(id: Option<u64>, live: bool) -> Result<()> {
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

    let mut created = etc::transition(Path::new("/etc"), old.as_ref(), new.as_ref())?;
    if let Some(m) = &new {
        etc::merge_lines(m.id)?;
        created.extend(etc::populate_var(m.id)?);
    }
    restorecon(&created);
    mark_etc(new.as_ref())?;
    point_to(id)?;
    st.current = id;
    if st.prepared.as_ref().map(|p| p.id) == id {
        st.prepared = None;
    }
    st.save()?;
    if live {
        merge_now(merged.as_ref(), new.as_ref())?;
        follow_package();
    }
    let _ = fs::remove_file(BOOT_FLAG);
    Ok(())
}

/// Reload, not restart: that swaps the merged tree in one step. With a restart, systemd
/// re-reads units while they are gone and running sockets from the layer lose their fds.
fn refresh() -> Result<()> {
    run(Command::new("systemctl").args(["reload-or-restart", "systemd-sysext.service"]))
        .context("merging extensions")
}

fn merge_now(old: Option<&Manifest>, new: Option<&Manifest>) -> Result<()> {
    refresh()?;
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
    if !updated.is_empty() {
        try_run("systemctl", std::iter::once("try-restart").chain(updated));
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
        try_run(
            "systemctl",
            ["start", "--no-block"].into_iter().chain(start.iter().map(|s| s.as_str())),
        );
    }
    Ok(())
}

/// Early boot, before systemd-sysext: only offer a layer built for exactly this image.
/// After an image update or rollback this may be another generation, or none.
pub fn boot_select() -> Result<()> {
    let st = State::load()?;
    let base = sandbox::base_id()?;
    let request = Request::load()?;
    let mut gens = generations()?;
    gens.retain(|m| m.base_id == base);
    let current = gens.iter().find(|m| Some(m.id) == st.current);
    let exact = current.or_else(|| gens.iter().find(|m| m.request == request));
    // The request may have changed since this image last ran. Until the layer is rebuilt, the
    // latest one that fits the image beats having none.
    let pick = if request.is_empty() { current } else { exact.or(gens.first()) };
    let id = pick.map(|m| m.id);

    if id != st.current {
        println!(
            "using generation {} for base image {base}",
            id.map_or("-".into(), |i| i.to_string())
        );
    }
    if pick.is_none() && !request.is_empty() {
        // Leave /etc alone, the rebuild takes it from here.
        point_to(None)?;
    } else if let Err(e) = switch(id, false) {
        // Nothing is running yet, so /etc can follow before anything reads it. If that fails,
        // a layer with incomplete configuration is still better than none.
        eprintln!("updating /etc failed: {e:#}");
        point_to(id)?;
    }
    // Last, because `switch` clears it.
    if exact.is_none() && !request.is_empty() {
        fs::create_dir_all("/run/rpm-sysext")?;
        fs::write(BOOT_FLAG, "")?;
        println!("no layer with the requested packages for base image {base}; building one later");
    }
    Ok(())
}

pub fn boot_units() -> Result<()> {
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
        try_run("systemctl", ["start", "--no-block", "rpm-sysext-rebuild.service"]);
    }
    Ok(())
}

pub fn is_stale() -> bool {
    Path::new(BOOT_FLAG).exists()
}

/// Early boot needs this program before any layer is merged, so it runs from /var. When the
/// packaged copy is newer, have it take over. Failing to do so is not worth failing for.
pub fn follow_package() {
    let bin = root("bin/rpm-sysext");
    let (Ok(new), Ok(old)) = (fs::read(PACKAGED), fs::read(&bin)) else { return };
    let Ok(text) = output(Command::new(PACKAGED).arg("--version")) else { return };
    let version = text.trim().rsplit(' ').next().unwrap_or_default();
    if new == old || !at_least(version, env!("CARGO_PKG_VERSION")) {
        return;
    }
    println!("Updating rpm-sysext itself to the packaged {version}.");
    try_run(PACKAGED, ["internal", "take-over"]);
}

/// Older packages stay out: they come back with old generations and base images.
fn at_least(version: &str, than: &str) -> bool {
    let parse = |v: &str| v.split('.').map(|n| n.parse().ok()).collect::<Option<Vec<u64>>>();
    parse(version).is_some_and(|v| Some(v) >= parse(than))
}

/// Install this binary where early boot can run it, and put it on PATH through a tiny
/// extension of its own that does not depend on the base image version.
pub fn self_install() -> Result<()> {
    if fs::File::create("/etc/.rpm-sysext-probe").is_err() {
        bail!("/etc is not writable");
    }
    fs::remove_file("/etc/.rpm-sysext-probe")?;
    take_over()?;
    refresh()?;
    println!("Installed. `rpm-sysext` is now on PATH and layers are restored at boot.");
    Ok(())
}

/// Everything `self_install` does except merging the extension.
pub fn take_over() -> Result<()> {
    let bin = root("bin/rpm-sysext");
    fs::create_dir_all(bin.parent().unwrap())?;
    let me = std::env::current_exe()?;
    if me != bin {
        let tmp = root("bin/.new");
        fs::copy(&me, &tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, &bin)?;
    }
    let selinux = Path::new("/sys/fs/selinux/enforce").exists();
    if selinux {
        run(Command::new("chcon").args(["-u", "system_u", "-t", "bin_t"]).arg(&bin))?;
    }
    let ext = Path::new(EXTENSIONS).join("rpm-sysext-cli");
    let rel = ext.join("usr/lib/extension-release.d");
    fs::create_dir_all(&rel)?;
    fs::create_dir_all(ext.join("usr/bin"))?;
    fs::write(rel.join("extension-release.rpm-sysext-cli"), "ID=_any\n")?;
    let l = ext.join("usr/bin/rpm-sysext");
    if !exists(&l) {
        std::os::unix::fs::symlink(&bin, &l)?;
    }
    let fc = "/etc/selinux/targeted/contexts/files/file_contexts";
    if selinux && Path::new(fc).exists() {
        run(Command::new("setfiles").arg("-F").arg("-r").arg(&ext).arg(fc).arg(&ext))?;
    }
    let mut files = Vec::new();
    for (name, text) in [
        ("rpm-sysext-select.service", include_str!("../units/rpm-sysext-select.service")),
        ("rpm-sysext-units.service", include_str!("../units/rpm-sysext-units.service")),
        ("rpm-sysext-rebuild.service", include_str!("../units/rpm-sysext-rebuild.service")),
        ("rpm-sysext-prepare.service", include_str!("../units/rpm-sysext-prepare.service")),
        ("rpm-sysext-prepare.path", include_str!("../units/rpm-sysext-prepare.path")),
    ] {
        let p = format!("/etc/systemd/system/{name}");
        fs::write(&p, text)?;
        files.push(p);
    }
    restorecon(&files);
    run(Command::new("systemctl").arg("daemon-reload"))?;
    run(Command::new("systemctl").args([
        "enable",
        "--quiet",
        "systemd-sysext.service",
        "rpm-sysext-select.service",
        "rpm-sysext-units.service",
        "rpm-sysext-prepare.path",
    ]))?;
    run(Command::new("systemctl").args(["start", "rpm-sysext-prepare.path"]))
}

pub fn self_uninstall() -> Result<()> {
    switch(None, true)?;
    Request::default().save()?;
    const ENABLED: [&str; 3] =
        ["rpm-sysext-select.service", "rpm-sysext-units.service", "rpm-sysext-prepare.path"];
    try_run("systemctl", ["disable"].iter().chain(&ENABLED));
    try_run("systemctl", ["stop", "rpm-sysext-prepare.path"]);
    for n in ENABLED.iter().chain(&["rpm-sysext-rebuild.service", "rpm-sysext-prepare.service"]) {
        let _ = fs::remove_file(format!("/etc/systemd/system/{n}"));
    }
    let _ = fs::remove_dir_all(Path::new(EXTENSIONS).join("rpm-sysext-cli"));
    refresh()?;
    try_run("systemctl", ["daemon-reload"]);
    fs::remove_dir_all(ROOT)?;
    println!("Removed.");
    Ok(())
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
