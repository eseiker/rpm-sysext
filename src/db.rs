//! The database of installed packages. It decides what the base image is, what a layer adds to
//! it and which package a file is from. The program that resolves dependencies and downloads
//! packages is a separate choice, see `solver`.
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `name.arch` -> version
pub type Pkgs = BTreeMap<String, String>;

pub trait Database {
    /// The database file below /usr. Its content identifies the base image.
    fn file(&self) -> Result<PathBuf>;
    fn installed(&self) -> Result<Pkgs>;
    /// Does an installed package satisfy this request? Patterns are left to the solver.
    fn provides(&self, spec: &str) -> bool;
    /// The names of the installed packages behind these requests and of all that need them.
    fn with_dependents(&self, specs: &[String]) -> Result<BTreeSet<String>>;
    /// The package, with version, that a file is from.
    fn owner(&self, path: &Path) -> Result<Option<String>>;
    /// File name suffix of packages.
    fn suffix(&self) -> &'static str;
    /// (name, canonical file name) of a package file.
    fn identify(&self, file: &Path) -> Result<(String, String)>;
    /// Copies of configuration files that upgrades leave behind.
    fn is_leftover(&self, name: &str) -> bool;
    /// Paths in /var that belong to the package manager and not to a package.
    fn private_var(&self) -> &'static [&'static str];
}

pub fn host() -> Result<&'static dyn Database> {
    if Path::new("/usr/bin/rpm").exists() {
        return Ok(&Rpm);
    }
    bail!("no supported package database (rpm) in the base image")
}

pub fn package_name(key: &str) -> &str {
    key.rsplit_once('.').map_or(key, |(n, _)| n)
}

struct Rpm;

/// The names of the installed packages in the output of a failed `rpm -e --test`:
/// `x >= 1 is needed by (installed) name-epoch:version-release.arch`
fn needed_by(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|l| l.split_once(" is needed by (installed) "))
        .filter_map(|(_, nevra)| nevra.trim().rsplitn(3, '-').nth(2))
}

impl Database for Rpm {
    fn file(&self) -> Result<PathBuf> {
        ["/usr/lib/sysimage/rpm", "/usr/share/rpm"]
            .iter()
            .map(|d| Path::new(d).join("rpmdb.sqlite"))
            .find(|p| p.exists())
            .context("no rpm database found in /usr")
    }

    fn installed(&self) -> Result<Pkgs> {
        let q = output(Command::new("rpm").args(["-qa", "--qf", "%{NAME}.%{ARCH}\t%{EVR}\n"]))?;
        let mut out = Pkgs::new();
        for (k, v) in q.lines().filter_map(|l| l.split_once('\t')) {
            if k.starts_with("gpg-pubkey.") {
                continue;
            }
            // Install-only packages can be there more than once.
            out.entry(k.into()).and_modify(|e| *e = format!("{e},{v}")).or_insert_with(|| v.into());
        }
        Ok(out)
    }

    fn provides(&self, spec: &str) -> bool {
        let ask = |args: &[&str]| {
            Command::new("rpm").args(args).output().is_ok_and(|o| o.status.success())
        };
        !spec.starts_with('@')
            && !spec.contains(['*', '?', '['])
            // The first form also knows `name.arch` and `name-version`.
            && (ask(&["-q", spec]) || ask(&["-q", "--whatprovides", spec]))
    }

    fn with_dependents(&self, specs: &[String]) -> Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for s in specs {
            let ask = |args: &[&str]| -> Result<Option<String>> {
                let o =
                    Command::new("rpm").args(["-q", "--qf", "%{NAME}\n"]).args(args).output()?;
                Ok(o.status.success().then(|| String::from_utf8_lossy(&o.stdout).into_owned()))
            };
            let found = match ask(&[s])? {
                Some(n) => n,
                None => ask(&["--whatprovides", s])?.with_context(|| format!("{s} not found"))?,
            };
            names.extend(found.lines().map(String::from));
        }
        loop {
            let o = Command::new("rpm")
                .args(["-e", "--test", "--allmatches"])
                .args(&names)
                .env("LC_ALL", "C")
                .output()?;
            if o.status.success() {
                return Ok(names);
            }
            let text = String::from_utf8_lossy(&o.stderr);
            let before = names.len();
            names.extend(needed_by(&text).map(String::from));
            if names.len() == before {
                bail!("looking for dependents failed: {}", text.trim());
            }
        }
    }

    fn owner(&self, path: &Path) -> Result<Option<String>> {
        let o = Command::new("rpm").args(["-qf", "--qf", "%{NVRA}\n"]).arg(path).output()?;
        let first = String::from_utf8_lossy(&o.stdout).lines().next().map(str::to_string);
        Ok(first.filter(|_| o.status.success()))
    }

    fn suffix(&self) -> &'static str {
        ".rpm"
    }

    fn identify(&self, file: &Path) -> Result<(String, String)> {
        let q =
            output(Command::new("rpm").args(["-qp", "--qf", "%{NAME}\t%{NVRA}.rpm"]).arg(file))?;
        let (name, file) = q.split_once('\t').context("not an rpm")?;
        Ok((name.into(), file.into()))
    }

    fn is_leftover(&self, name: &str) -> bool {
        [".rpmnew", ".rpmorig", ".rpmsave"].iter().any(|s| name.ends_with(s))
    }

    fn private_var(&self) -> &'static [&'static str] {
        &["lib/rpm", "lib/rpm-state"]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn needed_by() {
        let text = "error: Failed dependencies:
\tglib2 >= 2.80.4 is needed by (installed) NetworkManager-1:1.58.0-1.el10.x86_64
\tnano = 8.7.1-2.fc44 is needed by (installed) nano-default-editor-8.7.1-2.fc44.noarch\n";
        let names: Vec<_> = super::needed_by(text).collect();
        assert_eq!(names, ["NetworkManager", "nano-default-editor"]);
    }
}
