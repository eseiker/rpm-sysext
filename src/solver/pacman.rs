//! Arch Linux has no versions that go together other than all of today's. A package of today on
//! top of last week's image is a partial upgrade, which breaks as soon as a library changes. So
//! this installs what the repositories had when the image was made: the image brings the sync
//! databases of that moment, or else the Arch Linux Archive has them, and the archive keeps the
//! package files. New versions come with new images.
use super::{transaction, Change, Options, Solver, CONFIG};
use crate::db::Pkgs;
use crate::sandbox::bind;
use crate::util::*;
use anyhow::{Context, Result};
use std::fs;
use std::path::Path;

pub struct Pacman;

/// Repositories that the archive has.
const ARCHIVED: &[&str] = &["core", "extra", "multilib"];
const ARCHIVE: &str = "https://archive.archlinux.org/repos";
/// Bound from the host's cache.
const CACHE: &str = "/var/cache/pacman";

struct Section {
    name: String,
    lines: Vec<String>,
}

fn sections(conf: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for l in conf.lines() {
        if let Some(n) = l.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push(Section { name: n.into(), lines: vec![] });
        } else if let Some(s) = out.last_mut() {
            s.lines.push(l.into());
        }
    }
    out
}

/// `conf` is what `pacman-conf` prints: everything resolved, no includes. Keeps the repositories
/// for which `servers` has an answer.
fn rewrite(
    conf: &str,
    cache_only: bool,
    servers: impl Fn(&str, Vec<String>) -> Option<Vec<String>>,
) -> String {
    let mut out = String::new();
    for s in sections(conf) {
        let is =
            |l: &str, keys: &[&str]| keys.contains(&l.split('=').next().unwrap_or_default().trim());
        if s.name == "options" {
            out += "[options]\n";
            for l in s.lines.iter().filter(|l| !is(l, &["CacheDir", "LogFile"])) {
                out += &format!("{l}\n");
            }
            out += &format!("CacheDir = {CACHE}/pkg/\nLogFile = {CONFIG}/pacman.log\n");
            if cache_only {
                out += "XferCommand = /usr/bin/false\n";
            }
            continue;
        }
        let (urls, rest): (Vec<_>, Vec<_>) = s.lines.iter().partition(|l| is(l, &["Server"]));
        let urls = urls.iter().filter_map(|l| Some(l.split_once('=')?.1.trim().into())).collect();
        let Some(urls) = servers(&s.name, urls) else { continue };
        out += &format!("[{}]\n", s.name);
        for l in rest {
            out += &format!("{l}\n");
        }
        for u in urls {
            out += &format!("Server = {u}\n");
        }
    }
    out
}

/// The archive has a snapshot a day. Look at the ones around the moment the image was made.
fn archive(made: i64) -> Vec<String> {
    let day = |d: i64| chrono::DateTime::from_timestamp(made + d * 86400, 0);
    [0, 1, -1, 2]
        .iter()
        .filter_map(|d| Some(day(*d)?.format("%Y/%m/%d")))
        .map(|d| format!("{ARCHIVE}/{d}/$repo/os/$arch"))
        .collect()
}

impl Pacman {
    fn run(&self, what: &str, verb: &str, o: &Options, specs: &[String]) -> Result<()> {
        let mut options = vec![format!("--config={CONFIG}/pacman.conf"), "--noconfirm".to_string()];
        options.extend(o.extra.iter().cloned());
        let args: Vec<_> = std::iter::once("--".into()).chain(specs.iter().cloned()).collect();
        transaction(&sentence(what, specs), &["pacman", verb], &options, &args)
    }
}

impl Solver for Pacman {
    fn program(&self) -> &'static str {
        "pacman"
    }

    fn caches(&self) -> &'static [&'static str] {
        &["cache/pacman"]
    }

    fn private_var(&self) -> &'static [&'static str] {
        &[]
    }

    fn is_repo_config(&self, rel: &str) -> bool {
        rel == "pacman.conf" || rel.starts_with("pacman.d/")
    }

    fn prepare(&self, o: &Options, base_id: &str) -> Result<()> {
        let conf = output(&mut std::process::Command::new("pacman-conf"))?;
        let db = Path::new("/").join(crate::db::pacman_path().context("no DBPath")?).join("sync");
        // Not in the layer: large, and the same for all layers of an image.
        let all = Path::new(CACHE).join("sync");
        let sync = all.join(base_id);
        let new = !sync.exists();
        fs::create_dir_all(&sync)?;
        if db.is_dir() && new {
            for e in fs::read_dir(&db)? {
                let e = e?;
                copy_node(&e.path(), &sync.join(e.file_name()))?;
            }
        }
        for e in fs::read_dir(&all)? {
            let e = e?;
            let age = e.metadata()?.modified()?.elapsed().unwrap_or_default();
            if e.file_name() != base_id && age.as_secs() > 60 * 86400 {
                fs::remove_dir_all(e.path())?;
            }
        }
        fs::create_dir_all(&db)?;
        bind(&sync, &db)?;
        fs::create_dir_all(format!("{CACHE}/pkg"))?;

        let made = archive(crate::db::pacman_built(Path::new("/"))?);
        // Arch Linux ARM has no archive.
        let archived = |repo: &str| std::env::consts::ARCH == "x86_64" && ARCHIVED.contains(&repo);
        let all_servers = |repo: &str, mut urls: Vec<String>| {
            if archived(repo) {
                urls.extend(made.clone());
            }
            Some(urls)
        };
        fs::write(format!("{CONFIG}/pacman.conf"), rewrite(&conf, o.cache_only, all_servers))?;
        if o.cache_only {
            return Ok(());
        }

        // Databases that the image did not bring, and those of repositories without an archive.
        let have = |repo: &str| sync.join(format!("{repo}.db")).exists();
        let wanted = |repo: &str, urls: Vec<String>| match (archived(repo), have(repo)) {
            (true, true) => None,
            (true, false) => Some(made.clone()),
            (false, true) if !o.refresh => None,
            (false, _) => Some(urls),
        };
        let conf = rewrite(&conf, false, wanted);
        if sections(&conf).len() > 1 {
            let path = format!("{CONFIG}/sync.conf");
            fs::write(&path, conf)?;
            transaction(
                "Downloading package databases",
                &["pacman", "-Sy"],
                &[format!("--config={path}")],
                &[],
            )?;
        }
        Ok(())
    }

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()> {
        self.run("Removing", "-Rc", o, specs)
    }

    fn update(&self, o: &Options, names: &[String]) -> Result<()> {
        self.run("Updating", "-S", o, names)
    }

    fn replace(&self, o: &Options, files: &[String]) -> Result<()> {
        self.run("Replacing", "-U", o, files)
    }

    fn install(&self, o: &Options, specs: &[String], _locked: &Pkgs) -> Result<()> {
        // Installed packages only change if something needs a newer version. With databases from
        // the same time as the image that does not happen, and the caller checks.
        let (files, names): (Vec<_>, Vec<_>) =
            specs.iter().cloned().partition(|s| s.starts_with('/'));
        if !files.is_empty() {
            self.run("Installing", "-U", o, &files)?;
        }
        if !names.is_empty() {
            let o = Options { extra: [&["--needed".into()], &o.extra[..]].concat(), ..*o };
            self.run("Installing", "-S", &o, &names)?;
        }
        Ok(())
    }

    fn change(&self, o: &Options, c: &Change, locked: &Pkgs) -> Result<bool> {
        if !c.gone.is_empty() || c.specs.iter().any(|s| s.starts_with('/')) {
            return Ok(false);
        }
        self.install(o, &[&c.sync[..], &c.specs].concat(), locked)?;
        Ok(true)
    }

    fn query(&self, verb: &'static str) -> Option<Vec<&'static str>> {
        Some(match verb {
            "search" => vec!["pacman", "-Ss"],
            "info" => vec!["pacman", "-Si"],
            "list" => vec!["pacman", "-Q"],
            "provides" => vec!["pacman", "-F"],
            "repolist" => vec!["pacman-conf", "--repo-list"],
            _ => return None,
        })
    }

    fn refresh_metadata(&self) -> Result<()> {
        println!("Packages come from the time the image was made; there is nothing to refresh.");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config() {
        let conf = "[options]\nDBPath = /usr/x/\nCacheDir = /a/\nLogFile = /b\n\
                    [core]\nServer = https://m/$repo\nSigLevel = PackageRequired\n\
                    [mine]\nServer = https://me\n";
        let out = rewrite(conf, true, |r, mut u| {
            u.push("https://archive".into());
            (r == "core").then_some(u)
        });
        assert!(!out.contains("/a/") && !out.contains("mine") && out.contains("/usr/x/"));
        assert!(out.contains("XferCommand"));
        let mirror = out.find("Server = https://m/$repo").unwrap();
        assert!(mirror < out.find("Server = https://archive").unwrap());
        assert_eq!(
            archive(1_798_095_502)[1],
            "https://archive.archlinux.org/repos/2026/12/25/$repo/os/$arch"
        );
    }
}
