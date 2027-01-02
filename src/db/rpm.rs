//! Fedora and Enterprise Linux.
use super::{Database, Pkgs};
use crate::sandbox::Image;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Rpm;

/// The names of the installed packages in the output of a failed `rpm -e --test`:
/// `x >= 1 is needed by (installed) name-epoch:version-release.arch`
fn needed_by(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|l| l.split_once(" is needed by (installed) "))
        .filter_map(|(_, nevra)| nevra.trim().rsplitn(3, '-').nth(2))
}

impl Rpm {
    fn file(root: &Path) -> Option<PathBuf> {
        ["usr/lib/sysimage/rpm", "usr/share/rpm"]
            .iter()
            .map(|d| root.join(d).join("rpmdb.sqlite"))
            .find(|p| p.exists())
    }
}

impl Database for Rpm {
    fn tool(&self) -> &'static str {
        "rpm-sysext"
    }

    fn found(&self) -> bool {
        Self::file(Path::new("/")).is_some()
    }

    fn identity(&self, image: &Image) -> Result<String> {
        sha256(&Self::file(&image.root).context("no rpm database found in /usr")?)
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

    fn record(&self, gone: &[&str], files: &[PathBuf]) -> Result<()> {
        let rpm = |action| {
            let mut c = Command::new("rpm");
            c.args([action, "--justdb", "--nodeps", "--noscripts", "--notriggers"]);
            c
        };
        if !gone.is_empty() {
            run(rpm("-e").arg("--allmatches").args(gone))?;
        }
        // The header of a package is enough, but has the digest and the signature of all of it.
        run(rpm("-i").args(["--nodigest", "--nosignature"]).args(files))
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

    fn is_package_file(&self, path: &str) -> bool {
        path.ends_with(".rpm")
    }

    fn identify(&self, file: &Path) -> Result<(String, String)> {
        let q =
            output(Command::new("rpm").args(["-qp", "--qf", "%{NAME}\t%{NVRA}.rpm"]).arg(file))?;
        let (name, file) = q.split_once('\t').context("not an rpm")?;
        Ok((name.into(), file.into()))
    }

    fn copies(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&[".rpmnew"], &[".rpmorig", ".rpmsave"])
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
