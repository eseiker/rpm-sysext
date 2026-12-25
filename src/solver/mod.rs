//! The program that resolves dependencies, downloads packages and runs the transaction. Several
//! of these can sit on top of one kind of package database, see `db`.
use crate::db::Pkgs;
use crate::platform::Repo;
use crate::util::*;
use anyhow::{anyhow, bail, Result};
use std::path::Path;
use std::process::Command;

mod apt;
mod dnf;
mod pacman;

pub trait Solver {
    fn program(&self) -> &'static str;
    /// Cache directories below /var that are worth keeping between builds.
    fn caches(&self) -> &'static [&'static str];
    /// Paths in /var that belong to the program and not to a package.
    fn private_var(&self) -> &'static [&'static str];
    /// Is this path in /etc a repository definition or a key for one?
    fn is_repo_config(&self, rel: &str) -> bool;

    /// Called in the sandbox before anything else, while /usr is still as in the image.
    fn prepare(&self, _o: &Options, _base_id: &str) -> Result<()> {
        Ok(())
    }
    /// What sets up a repository: paths below /etc for files called `name`, and their content.
    /// None if there is one with this ID already.
    fn repo(&self, _name: &str, id: &str, _keys: &Repo) -> Result<Vec<(String, String)>> {
        bail!("repository {id}: not supported with {}", self.program())
    }
    /// Called when there are more repositories than in `prepare`.
    fn repos_added(&self, _o: &Options) -> Result<()> {
        Ok(())
    }
    /// Options to use repositories that are off by default.
    fn with_repos(&self, _ids: &[String]) -> Vec<String> {
        Vec::new()
    }
    fn remove(&self, o: &Options, specs: &[String]) -> Result<()>;
    /// Move installed packages to the repository version.
    fn update(&self, o: &Options, names: &[String]) -> Result<()>;
    /// Move installed packages to what the repositories prefer, even if that is older.
    fn sync(&self, o: &Options, names: &[String]) -> Result<()> {
        self.update(o, names)
    }
    /// Replace installed packages with these files, even with older versions.
    fn replace(&self, o: &Options, files: &[String]) -> Result<()>;
    /// Add packages without touching the ones in `locked`.
    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()>;
    /// All of it in one transaction. False, with nothing done, if that is not possible.
    fn change(&self, o: &Options, c: &Change, locked: &Pkgs) -> Result<bool>;
    /// The command for `search`, `info`, `list`, `provides`, `repoquery` and `repolist`.
    fn query(&self, verb: &'static str) -> Option<Vec<&'static str>>;
    fn refresh_metadata(&self) -> Result<()>;
    /// In the sandbox: can packages be downloaded at all?
    fn online(&self) -> Result<()> {
        self.refresh_metadata()
    }
}

/// Several things at once, see `sync`, `remove` and `install`.
#[derive(Default)]
pub struct Change {
    pub sync: Vec<String>,
    /// Everything that goes, including dependents.
    pub gone: Vec<String>,
    pub specs: Vec<String>,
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
    match crate::db::host()?.tool() {
        "rpm-sysext" if has("dnf5") => Ok(&dnf::Dnf { program: "dnf5" }),
        "rpm-sysext" if has("dnf") => Ok(&dnf::Dnf { program: "dnf" }),
        "pacman-sysext" => Ok(&pacman::Pacman),
        "dpkg-sysext" if has("apt-get") => Ok(&apt::Apt),
        "dpkg-sysext" => bail!("no supported package manager (apt-get) in the base image"),
        _ => bail!("no supported package manager (dnf5 or dnf) in the base image"),
    }
}

/// Settings that the build makes up for the package manager. In the sandbox only.
pub const CONFIG: &str = "/run/sysext-solver";

/// Run a package manager inside the build sandbox. `what` says what for.
fn transaction(what: &str, cmd: &[&str], options: &[String], args: &[String]) -> Result<()> {
    // Own pid namespace: scriptlets cannot see or signal host processes, and with /run
    // hidden they cannot talk to the host's systemd either.
    const EXEC: &str =
        "mount --bind /proc/sys /proc/sys && mount -o remount,bind,ro /proc/sys && exec \"$@\"";
    let mut c = Command::new("unshare");
    c.args(["--pid", "--fork", "--kill-child", "--mount-proc"])
        .args(["/bin/sh", "-c", EXEC, "sh"])
        .args(cmd)
        .args(options)
        .args(args)
        .env("SYSTEMD_OFFLINE", "1")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("APT_CONFIG", format!("{CONFIG}/apt.conf"))
        .env("PYTHONUNBUFFERED", "1")
        .env("HOME", "/root");
    run_step(what, c).map_err(|_| anyhow!("`{} {}` failed", cmd.join(" "), args.join(" ")))
}
