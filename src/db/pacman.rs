//! Arch Linux. The database is a directory per package and has to be below /usr, which is where
//! bootc images move it to (`DBPath` in pacman.conf).
use super::{Database, Pkgs};
use crate::sandbox::Image;
use crate::util::*;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Pacman;

/// Where the database is, relative to the root.
pub fn db_path() -> Option<PathBuf> {
    let conf = fs::read_to_string("/etc/pacman.conf").ok()?;
    let set = conf.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| k.trim() == "DBPath");
    let p = set.map_or("/var/lib/pacman", |(_, v)| v.trim());
    Some(PathBuf::from(p.trim_matches('/')))
}

/// `%KEY%` followed by its values, one a line, and an empty line.
fn parse(desc: &str) -> BTreeMap<&str, &str> {
    let mut lines = desc.lines();
    let mut out = BTreeMap::new();
    while let Some(l) = lines.next() {
        if let Some(k) = l.strip_prefix('%').and_then(|l| l.strip_suffix('%')) {
            out.insert(k, lines.next().unwrap_or_default());
        }
    }
    out
}

/// The `desc` files of installed packages, by directory name.
fn descs(root: &Path) -> Result<BTreeMap<String, String>> {
    let dir = root.join(db_path().context("no pacman.conf")?).join("local");
    let mut out = BTreeMap::new();
    for e in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let e = e?;
        if let Ok(text) = fs::read_to_string(e.path().join("desc")) {
            out.insert(e.file_name().to_string_lossy().into_owned(), text);
        }
    }
    Ok(out)
}

/// When the newest package was installed, which is when the image was made.
pub fn built(root: &Path) -> Result<i64> {
    let all = descs(root)?;
    let dates = all.values().filter_map(|d| parse(d).get("INSTALLDATE")?.parse().ok());
    dates.max().context("no installation dates in the pacman database")
}

fn pacman(args: &[&str]) -> Command {
    let mut c = Command::new("pacman");
    c.args(args).env("LC_ALL", "C");
    c
}

impl Database for Pacman {
    fn tool(&self) -> &'static str {
        "pacman-sysext"
    }

    fn found(&self) -> bool {
        db_path().is_some_and(|p| p.starts_with("usr")) && descs(Path::new("/")).is_ok()
    }

    fn identity(&self, image: &Image) -> Result<String> {
        let mut h = Sha256::new();
        for (name, desc) in descs(&image.root)? {
            h.update(format!("{name}\n{desc}\n"));
        }
        Ok(hex(&h.finalize()))
    }

    fn installed(&self) -> Result<Pkgs> {
        let all = descs(Path::new("/"))?;
        let entry = |d: &String| {
            let d = parse(d);
            let arch = d.get("ARCH").copied().unwrap_or("any");
            Some((format!("{}.{arch}", d.get("NAME")?), d.get("VERSION")?.to_string()))
        };
        Ok(all.values().filter_map(entry).collect())
    }

    fn provides(&self, spec: &str) -> bool {
        // `repository/package` is fine for the solver
        let spec = spec.rsplit('/').next().unwrap_or(spec);
        pacman(&["-T", "--", spec]).output().is_ok_and(|o| o.status.success())
    }

    fn with_dependents(&self, specs: &[String]) -> Result<BTreeSet<String>> {
        let list = ["-Rc", "--print", "--print-format", "%n", "--"];
        Ok(output(pacman(&list).args(specs))?.lines().map(String::from).collect())
    }

    fn owner(&self, path: &Path) -> Result<Option<String>> {
        let o = pacman(&["-Qo", "--"]).arg(path).output()?;
        let text = String::from_utf8_lossy(&o.stdout);
        let by = text.trim().split_once(" is owned by ").map(|(_, p)| p.replace(' ', "-"));
        Ok(by.filter(|_| o.status.success()))
    }

    fn is_package_file(&self, path: &str) -> bool {
        [".pkg.tar.zst", ".pkg.tar.xz"].iter().any(|s| path.ends_with(s))
    }

    fn identify(&self, file: &Path) -> Result<(String, String)> {
        let q = output(pacman(&["-Qip", "--"]).arg(file))?;
        let get = |k: &str| {
            let mut fields = q.lines().filter_map(|l| l.split_once(" : "));
            fields.find(|(f, _)| f.trim() == k).map(|(_, v)| v.trim().to_string())
        };
        let (Some(name), Some(ver), Some(arch)) =
            (get("Name"), get("Version"), get("Architecture"))
        else {
            bail!("not a pacman package");
        };
        // The compression does not matter to pacman, whatever the name says.
        let canonical = format!("{name}-{ver}-{arch}.pkg.tar.zst");
        Ok((name, canonical))
    }

    fn copies(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&[".pacnew"], &[".pacsave", ".pacorig"])
    }

    fn is_leftover(&self, name: &str) -> bool {
        let (new, old) = self.copies();
        // The keyring comes with the image; gpg only touches its caches.
        name.starts_with("pacman.d/gnupg") || new.iter().chain(old).any(|s| name.ends_with(s))
    }

    fn private_var(&self) -> &'static [&'static str] {
        &["lib/pacman"]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn desc() {
        let d = super::parse("%NAME%\nnano\n\n%VERSION%\n8.7-1\n\n%DEPENDS%\na\nb\n\n");
        assert_eq!((d["NAME"], d["VERSION"], d["DEPENDS"]), ("nano", "8.7-1", "a"));
    }
}
