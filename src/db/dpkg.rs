//! Debian and derivatives. dpkg only knows /var/lib/dpkg, but bootc leaves /var alone when it
//! updates the image, so what is there describes the image that was installed first. The one of
//! the current image is still in the image: hidden below the mounted /var, or in
//! /usr/share/factory/var, where ostree deployments have the /var of an image.
//!
//! Layers have it in /usr/lib/sysimage/dpkg, and while there is a layer, /var/lib/dpkg is a
//! link to that.
use super::{Database, Pkgs};
use crate::sandbox::{Image, Layout};
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

pub struct Dpkg;

const LAYERED: &str = "/usr/lib/sysimage/dpkg";
const HOST: &str = "/var/lib/dpkg";
/// Of the transactions in the sandbox.
pub const LOG: &str = "/run/sysext-solver/dpkg.log";
/// What was in `HOST` before the first layer.
const ASIDE: &str = "/var/lib/dpkg.before-sysext";

fn in_image(image: &Image) -> Option<PathBuf> {
    [
        image.root.join("usr/lib/sysimage/dpkg"),
        image.root.join("usr/share/factory/var/lib/dpkg"),
        image.bare.join("var/lib/dpkg"),
    ]
    .into_iter()
    .find(|p| fs::metadata(p.join("status")).is_ok_and(|m| m.len() > 0))
}

fn query(args: &[&str]) -> Command {
    let mut c = Command::new("dpkg-query");
    c.args(args).env("LC_ALL", "C");
    c
}

/// `name`, `name:arch`, `name=version` or `name/release` as apt takes them.
fn split_spec(spec: &str) -> (&str, Option<&str>) {
    match spec.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (spec.split('/').next().unwrap_or(spec), None),
    }
}

/// The service that a path in /etc belongs to: `init.d/cups`, `rc2.d/S01cups`
fn init_script(name: &str) -> Option<&str> {
    match name.split_once('/')? {
        ("init.d", n) => Some(n),
        (dir, n) if dir.starts_with("rc") && dir.ends_with(".d") => n.get(3..),
        _ => None,
    }
}

/// The packages that keep others from being removed: ` foo depends on bar.`
fn dependents(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter(|l| l.starts_with(' '))
        .filter_map(|l| l.split_once(" depends on "))
        .map(|(p, _)| p.trim())
}

impl Database for Dpkg {
    fn tool(&self) -> &'static str {
        "dpkg-sysext"
    }

    fn found(&self) -> bool {
        Path::new("/usr/bin/dpkg").exists() && Path::new("/usr/share/dpkg").exists()
    }

    fn identity(&self, image: &Image) -> Result<String> {
        let db = in_image(image).context(
            "this image has no dpkg database, so there is no telling what is in it (it should \
             keep /var/lib/dpkg or move it to /usr/lib/sysimage/dpkg)",
        )?;
        sha256(&db.join("status"))
    }

    fn stage(&self, image: &Image, l: &Layout) -> Result<()> {
        let layered = Path::new(LAYERED);
        if !layered.join("status").exists() {
            // The /usr of the image is in place by now, and where it came from may be hidden.
            let here = Image { root: "/".into(), bare: image.bare.clone() };
            let from = in_image(&here).context("no dpkg database in the image")?;
            fs::create_dir_all(layered.parent().unwrap())?;
            for e in WalkDir::new(&from).sort_by_file_name() {
                let e = e?;
                copy_node(e.path(), &layered.join(e.path().strip_prefix(&from)?))?;
            }
        }
        let var = l.var.join("lib/dpkg");
        if var.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(&var)?;
        }
        if !exists(&var) {
            symlink(LAYERED, &var)?;
        }
        Ok(())
    }

    fn expose(&self, layered: bool) -> Result<()> {
        let (host, aside) = (Path::new(HOST), Path::new(ASIDE));
        let linked = fs::read_link(host).is_ok_and(|t| t == Path::new(LAYERED));
        if layered && !linked {
            if exists(host) {
                if exists(aside) {
                    fs::remove_dir_all(aside)?;
                }
                fs::rename(host, aside)?;
            }
            symlink(LAYERED, host)?;
        } else if !layered && linked && exists(aside) {
            fs::remove_file(host)?;
            fs::rename(aside, host)?;
        }
        Ok(())
    }

    fn installed(&self) -> Result<Pkgs> {
        const F: &str = "${db:Status-Abbrev}\t${Package}.${Architecture}\t${Version}\n";
        let q = output(&mut query(&["-W", "-f", F]))?;
        let entry = |l: &str| {
            let mut f = l.split('\t');
            let (status, k, v) = (f.next()?, f.next()?, f.next()?);
            // The second letter is the state; the first is what is wanted, like `hi` on hold.
            (status.chars().nth(1) == Some('i')).then(|| (k.to_string(), v.to_string()))
        };
        Ok(q.lines().filter_map(entry).collect())
    }

    fn disappeared(&self, key: &str) -> bool {
        // 2026-12-24 19:17:44 disappear linux-modules-rpi4:arm64 6.12-1 <none>
        let Some((name, _)) = key.rsplit_once('.') else { return false };
        fs::read_to_string(LOG).unwrap_or_default().lines().any(|l| {
            let mut f = l.split(' ').skip(2);
            f.next() == Some("disappear")
                && f.next().is_some_and(|p| p.split(':').next() == Some(name))
        })
    }

    fn provides(&self, spec: &str) -> bool {
        const F: &str = "${db:Status-Abbrev}\t${Package}\t${Version}\t${Provides}\n";
        if spec.contains(['*', '?', '[', '^', '$']) {
            return false;
        }
        let (name, version) = split_spec(spec);
        let good = |o: std::process::Output| {
            let text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.lines().filter(|l| l.chars().nth(1) == Some('i')).map(String::from).collect()
        };
        let ask = |args: &[&str]| -> Vec<String> {
            query(&["-W", "-f", F]).args(args).output().map(good).unwrap_or_default()
        };
        if let Some(l) = ask(&[name]).first() {
            return version.map_or(true, |v| l.split('\t').nth(2) == Some(v));
        }
        // Virtual packages: `mail-transport-agent, foo (= 1.0)`
        version.is_none()
            && ask(&[])
                .iter()
                .filter_map(|l| l.split('\t').nth(3))
                .any(|p| p.split(',').any(|p| p.split_whitespace().next() == Some(name)))
    }

    fn with_dependents(&self, specs: &[String]) -> Result<BTreeSet<String>> {
        let mut names: BTreeSet<String> =
            specs.iter().map(|s| split_spec(s).0.to_string()).collect();
        loop {
            let o = Command::new("dpkg")
                .args(["--simulate", "--remove"])
                .args(&names)
                .env("LC_ALL", "C")
                .output()?;
            if o.status.success() {
                // `name:arch` is only needed to tell architectures apart.
                let short = |n: String| n.split(':').next().unwrap_or(&n).to_string();
                return Ok(names.into_iter().map(short).collect());
            }
            let text = String::from_utf8_lossy(&o.stderr);
            let before = names.len();
            names.extend(dependents(&text).map(String::from));
            if names.len() == before {
                bail!("looking for dependents failed: {}", text.trim());
            }
        }
    }

    fn owner(&self, path: &Path) -> Result<Option<String>> {
        // Packages from before the merged /usr have /lib instead.
        let old = path.strip_prefix("/usr").map(|p| Path::new("/").join(p));
        for p in std::iter::once(path.to_path_buf()).chain(old.ok()) {
            let o = query(&["-S", "--"]).arg(&p).output()?;
            let text = String::from_utf8_lossy(&o.stdout);
            let line = text.lines().find(|l| !l.starts_with("diversion by "));
            if let Some((pkgs, _)) = line.and_then(|l| l.rsplit_once(": ")) {
                let first = pkgs.split(", ").next().unwrap_or(pkgs);
                let q = output(&mut query(&["-W", "-f", "${Package}_${Version}\n", first]))?;
                return Ok(q.lines().next().map(String::from));
            }
        }
        Ok(None)
    }

    fn is_package_file(&self, path: &str) -> bool {
        path.ends_with(".deb")
    }

    fn identify(&self, file: &Path) -> Result<(String, String)> {
        const F: &str = "--showformat=${Package}\t${Package}_${Version}_${Architecture}.deb";
        let q = output(Command::new("dpkg-deb").args(["-W", F]).arg(file))?;
        let (name, file) = q.split_once('\t').context("not a deb")?;
        Ok((name.into(), file.replace(':', "%3a")))
    }

    fn copies(&self) -> (&'static [&'static str], &'static [&'static str]) {
        (&[".dpkg-dist", ".dpkg-new", ".ucf-dist"], &[".dpkg-old", ".dpkg-tmp", ".ucf-old"])
    }

    fn is_leftover(&self, name: &str) -> bool {
        let (new, old) = self.copies();
        if new.iter().chain(old).any(|s| name.ends_with(s)) {
            return true;
        }
        // Init scripts next to a unit of the same name. When the system boots, systemd looks for
        // scripts without a unit before the layer with the unit is there, and starts them, even
        // if the unit is disabled.
        init_script(name)
            .is_some_and(|n| Path::new(&format!("/usr/lib/systemd/system/{n}.service")).exists())
    }

    fn private_var(&self) -> &'static [&'static str] {
        &[
            "lib/dpkg",
            "lib/ucf",
            "cache/debconf",
            "lib/systemd/deb-systemd-helper-enabled",
            "lib/systemd/deb-systemd-helper-masked",
            "lib/systemd/deb-systemd-user-helper-enabled",
            "lib/systemd/deb-systemd-user-helper-masked",
        ]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn specs() {
        assert_eq!(super::split_spec("nano=8.4-1"), ("nano", Some("8.4-1")));
        assert_eq!(super::split_spec("nano/trixie-backports"), ("nano", None));
        assert_eq!(super::split_spec("libc6:arm64"), ("libc6:arm64", None));
    }

    #[test]
    fn init_scripts() {
        assert_eq!(super::init_script("init.d/cups"), Some("cups"));
        assert_eq!(super::init_script("rc2.d/S01cups"), Some("cups"));
        assert_eq!(super::init_script("rcS.d"), None);
        assert_eq!(super::init_script("cups/cupsd.conf"), None);
    }

    #[test]
    fn dependents() {
        let text = "dpkg: dependency problems prevent removal of less:
 man-db depends on less.
 foo:amd64 depends on less (>= 1).

dpkg: error processing package less (--remove):
 dependency problems - not removing
Errors were encountered while processing:
 less\n";
        let names: Vec<_> = super::dependents(text).collect();
        assert_eq!(names, ["man-db", "foo:amd64"]);
    }
}
