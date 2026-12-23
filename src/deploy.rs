//! Making a generation current: /etc transition, merging, and nudging running services.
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

/// Ask a child in its own mount namespace, since an extension may be merged right now.
pub fn base_id() -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(output(Command::new(exe).args(["internal", "base-id"]))?.trim().to_string())
}

pub fn print_base_id() -> Result<()> {
    sandbox::enter_private_mounts()?;
    sandbox::reveal_base()?;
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
    // /etc follows the current generation even while an older one is still merged.
    let old = st.current_manifest()?;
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
    point_to(id)?;
    st.current = id;
    st.save()?;
    if live {
        merge_now(merged.as_ref(), new.as_ref())?;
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
    if !new.tmpfiles.is_empty() {
        try_run(
            "systemd-tmpfiles",
            std::iter::once("--create").chain(new.tmpfiles.iter().map(|s| s.as_str())),
        );
    }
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
    let gens = generations()?;
    let current = gens.iter().find(|m| Some(m.id) == st.current);
    let request = Request::load()?;
    let pick = match current {
        Some(m) if m.base_id == base => Some(m.id),
        _ if request.is_empty() => None,
        _ => gens.iter().find(|m| m.base_id == base && m.request == request).map(|m| m.id),
    };
    point_to(pick)?;
    fs::create_dir_all("/run/rpm-sysext")?;
    if pick != st.current || (pick.is_none() && !request.is_empty()) {
        fs::write(BOOT_FLAG, "")?;
        println!("no layer for base image {base} is current; it will be rebuilt or switched");
    }
    Ok(())
}

pub fn boot_units() -> Result<()> {
    if Path::new(BOOT_FLAG).exists() {
        try_run("systemctl", ["start", "--no-block", "rpm-sysext-rebuild.service"]);
    } else if let Some(m) = State::load()?.current_manifest()? {
        if !m.udev_rules.is_empty() {
            try_run("udevadm", ["control", "--reload"]);
            try_run("udevadm", ["trigger"]);
        }
        start_units(&m)?;
    }
    Ok(())
}

pub fn is_stale() -> bool {
    Path::new(BOOT_FLAG).exists()
}

/// Install this binary where early boot can run it, and put it on PATH through a tiny
/// extension of its own that does not depend on the base image version.
pub fn self_install() -> Result<()> {
    if fs::File::create("/etc/.rpm-sysext-probe").is_err() {
        bail!("/etc is not writable");
    }
    fs::remove_file("/etc/.rpm-sysext-probe")?;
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
    ]))?;
    refresh()?;
    println!("Installed. `rpm-sysext` is now on PATH and layers are restored at boot.");
    Ok(())
}

pub fn self_uninstall() -> Result<()> {
    switch(None, true)?;
    Request::default().save()?;
    try_run("systemctl", ["disable", "rpm-sysext-select.service", "rpm-sysext-units.service"]);
    for n in ["select", "units", "rebuild"] {
        let _ = fs::remove_file(format!("/etc/systemd/system/rpm-sysext-{n}.service"));
    }
    let _ = fs::remove_dir_all(Path::new(EXTENSIONS).join("rpm-sysext-cli"));
    refresh()?;
    try_run("systemctl", ["daemon-reload"]);
    fs::remove_dir_all(ROOT)?;
    println!("Removed.");
    Ok(())
}
