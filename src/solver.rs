//! The program that resolves dependencies, downloads packages and runs the transaction. Several
//! of these can sit on top of one kind of package database, see `db`.
use crate::db::{package_name, Pkgs};
use crate::util::*;
use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::Command;

pub trait Solver {
    fn program(&self) -> &'static str;
    /// Cache directories below /var that are worth keeping between builds.
    fn caches(&self) -> &'static [&'static str];
    /// Paths in /var that belong to the program and not to a package.
    fn private_var(&self) -> &'static [&'static str];
    /// Is this path in /etc a repository definition or a key for one?
    fn is_repo_config(&self, rel: &str) -> bool;

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()>;
    /// Move installed packages to the repository version.
    fn update(&self, o: &Options, names: &[String]) -> Result<()>;
    /// Replace installed packages with these files, even with older versions.
    fn replace(&self, o: &Options, files: &[String]) -> Result<()>;
    /// Add packages without touching the ones in `locked`.
    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()>;
    fn refresh_metadata(&self) -> Result<()>;
}

#[derive(Default)]
pub struct Options {
    /// Check for new metadata even if the cached one has not expired.
    pub refresh: bool,
    pub cache_only: bool,
    /// Passed through from the user.
    pub extra: Vec<String>,
}

pub fn host() -> Result<&'static dyn Solver> {
    let has = |p: &str| Path::new("/usr/bin").join(p).exists();
    if has("dnf5") {
        return Ok(&Dnf { program: "dnf5" });
    }
    if has("dnf") {
        return Ok(&Dnf { program: "dnf" });
    }
    bail!("no supported package manager (dnf5 or dnf) in the base image")
}

/// Run a package manager inside the build sandbox.
fn transaction(cmd: &[&str], options: &[String], specs: &[String]) -> Result<()> {
    // Own pid namespace: scriptlets cannot see or signal host processes, and with /run
    // hidden they cannot talk to the host's systemd either.
    const EXEC: &str =
        "mount --bind /proc/sys /proc/sys && mount -o remount,bind,ro /proc/sys && exec \"$@\"";
    run(Command::new("unshare")
        .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["/bin/sh", "-c", EXEC, "sh"])
        .args(cmd)
        .args(options)
        .arg("--")
        .args(specs)
        .env("SYSTEMD_OFFLINE", "1")
        .env("HOME", "/root"))
    .map_err(|_| anyhow!("`{} {}` failed", cmd.join(" "), specs.join(" ")))
}

/// dnf 4 and dnf 5 agree on everything we need.
struct Dnf {
    program: &'static str,
}

impl Dnf {
    fn run(&self, verb: &str, o: &Options, extra: &[String], specs: &[String]) -> Result<()> {
        let mut options = vec!["-y".to_string(), "--setopt=keepcache=True".into()];
        if o.refresh {
            options.push("--refresh".into());
        }
        if o.cache_only {
            options.push("--cacheonly".into());
        }
        options.extend(o.extra.iter().chain(extra).cloned());
        transaction(&[self.program, verb], &options, specs)
    }
}

impl Solver for Dnf {
    fn program(&self) -> &'static str {
        self.program
    }

    fn caches(&self) -> &'static [&'static str] {
        &["cache/dnf", "cache/libdnf5"]
    }

    fn private_var(&self) -> &'static [&'static str] {
        &["lib/dnf"]
    }

    fn is_repo_config(&self, rel: &str) -> bool {
        ["yum.repos.d/", "pki/rpm-gpg/", "dnf/", "yum/"].iter().any(|d| rel.starts_with(d))
    }

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()> {
        self.run("remove", o, &["--setopt=clean_requirements_on_remove=False".into()], specs)
    }

    fn update(&self, o: &Options, names: &[String]) -> Result<()> {
        self.run("upgrade", o, &[], names)
    }

    fn replace(&self, o: &Options, files: &[String]) -> Result<()> {
        self.run("install", o, &["--allowerasing".into()], files)
    }

    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()> {
        // Hide other versions of what the image has from the solver, so that it picks versions
        // that fit the image or fails, instead of upgrading the image piecemeal.
        let mut names: Vec<_> = locked.keys().map(|k| package_name(k)).collect();
        names.dedup();
        self.run("install", o, &[format!("--exclude={}", names.join(","))], specs)
    }

    fn refresh_metadata(&self) -> Result<()> {
        run(Command::new(self.program).args(["makecache", "--refresh"]))
    }
}
