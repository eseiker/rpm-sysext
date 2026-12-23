//! The program that resolves dependencies, downloads packages and runs the transaction. Several
//! of these can sit on top of one kind of package database, see `db`.
use crate::db::{self, package_name, Pkgs};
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
    /// `remove` and `install` in one transaction. False, with nothing done, if that is not
    /// possible. `gone` has to name everything that goes, including dependents.
    fn swap(&self, o: &Options, gone: &[String], specs: &[String], locked: &Pkgs) -> Result<bool>;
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
fn transaction(cmd: &[&str], options: &[String], args: &[String]) -> Result<()> {
    // Own pid namespace: scriptlets cannot see or signal host processes, and with /run
    // hidden they cannot talk to the host's systemd either.
    const EXEC: &str =
        "mount --bind /proc/sys /proc/sys && mount -o remount,bind,ro /proc/sys && exec \"$@\"";
    run(Command::new("unshare")
        .args(["--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["/bin/sh", "-c", EXEC, "sh"])
        .args(cmd)
        .args(options)
        .args(args)
        .env("SYSTEMD_OFFLINE", "1")
        .env("HOME", "/root"))
    .map_err(|_| anyhow!("`{} {}` failed", cmd.join(" "), args.join(" ")))
}

/// dnf 4 and dnf 5 agree on everything we need.
struct Dnf {
    program: &'static str,
}

impl Dnf {
    fn run(&self, verb: &str, o: &Options, extra: &[String], specs: &[String]) -> Result<()> {
        let args: Vec<_> = std::iter::once("--".into()).chain(specs.iter().cloned()).collect();
        self.run_raw(verb, o, extra, &args)
    }

    fn run_raw(&self, verb: &str, o: &Options, extra: &[String], args: &[String]) -> Result<()> {
        let mut options = vec!["-y".to_string(), "--setopt=keepcache=True".into()];
        if o.refresh {
            options.push("--refresh".into());
        }
        if o.cache_only {
            options.push("--cacheonly".into());
        }
        options.extend(o.extra.iter().chain(extra).cloned());
        transaction(&[self.program, verb], &options, args)
    }

    /// Hide other versions of what the image has from the solver, so that it picks versions
    /// that fit the image or fails, instead of upgrading the image piecemeal.
    fn lock(locked: &Pkgs) -> String {
        let mut names: Vec<_> = locked.keys().map(|k| package_name(k)).collect();
        names.dedup();
        format!("--exclude={}", names.join(","))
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
        self.run("install", o, &[Self::lock(locked)], specs)
    }

    fn swap(&self, o: &Options, gone: &[String], specs: &[String], locked: &Pkgs) -> Result<bool> {
        let extra = ["--setopt=clean_requirements_on_remove=False".into(), Self::lock(locked)];
        if self.program == "dnf5" {
            let known = Command::new("dnf5").args(["do", "--help"]).output()?.status.success();
            if known {
                let mut args = vec!["--action=remove".to_string()];
                args.extend(gone.iter().cloned());
                args.push("--action=install".into());
                args.extend(specs.iter().cloned());
                self.run_raw("do", o, &extra, &args)?;
            }
            return Ok(known);
        }

        // The shell of dnf 4 can do it, but reports success whatever happens. Only use it for
        // requests that are easy to verify, which leaves out groups and patterns.
        let plain = |s: &String| {
            !s.starts_with(['@', '-', '#'])
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._+-:~^".contains(c))
        };
        if !gone.iter().chain(specs).all(plain) {
            return Ok(false);
        }
        let script = "/tmp/rpm-sysext.dnf";
        let lines = format!("remove {}\ninstall {}\nrun\n", gone.join(" "), specs.join(" "));
        std::fs::write(script, lines)?;
        self.run("shell", o, &extra, &[script.into()])?;
        let db = db::host()?;
        if let Some(k) = db.installed()?.keys().find(|k| gone.iter().any(|g| g == package_name(k)))
        {
            bail!("dnf did not remove {k}");
        }
        for s in specs {
            let there = match s.ends_with(db.suffix()) && Path::new(s).exists() {
                true => db.provides(&db.identify(Path::new(s))?.0),
                false => db.provides(s),
            };
            if !there {
                bail!("dnf did not install {s}");
            }
        }
        Ok(true)
    }

    fn refresh_metadata(&self) -> Result<()> {
        run(Command::new(self.program).args(["makecache", "--refresh"]))
    }
}
