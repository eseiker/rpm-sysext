//! What the platform (the hardware, or whoever boots this system) wants in the layer, next to what
//! was asked for by hand: files below `sysext-packages.d`, described in the README.
use crate::build::Job;
use crate::db::{package_name, Database};
use crate::sandbox::Image;
use crate::solver::{Options, Solver};
use crate::util::*;
use anyhow::{bail, Context, Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DIR: &str = "sysext-packages.d";

/// Settings of a repository, in the words of the package manager.
pub type Repo = BTreeMap<String, String>;

/// All files together, without what is for other images.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Platform {
    /// Where the rest comes from.
    pub files: Vec<String>,
    pub sets: Vec<Set>,
    pub repos: BTreeMap<String, Repo>,
}

/// The layer does not depend on the names of the files, which an installer may not know.
impl PartialEq for Platform {
    fn eq(&self, other: &Self) -> bool {
        (&self.sets, &self.repos) == (&other.sets, &other.repos)
    }
}

/// These belong together: without one of them, the others are left out as well.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Set {
    pub when: When,
    /// Only used for this set.
    pub repos: Vec<String>,
    pub packages: Vec<String>,
    /// Left out one by one if they cannot be installed.
    pub optional: Vec<String>,
    /// Packages of the image to take from the repositories instead.
    pub replace: Vec<String>,
    /// Units to enable.
    pub enable: Vec<String>,
    /// Files that have to be there in the end, or something is wrong.
    pub expect: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct When {
    pub family: Option<String>,
    pub version: Option<String>,
    pub arch: Option<String>,
    /// All of these packages are in the image. Only the build can tell.
    pub installed: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct File {
    set: Vec<Set>,
    repo: BTreeMap<String, BTreeMap<String, toml::Value>>,
}

/// The identity of an image as far as sets can ask for it.
struct Os {
    family: String,
    version: String,
}

impl Os {
    fn parse(os_release: &str) -> Self {
        let get = |key: &str| {
            let value =
                os_release.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| *k == key);
            value.map(|(_, v)| v.trim_matches(['"', '\'']).to_string()).unwrap_or_default()
        };
        let id = get("ID");
        let like = get("ID_LIKE");
        let is = |name: &str| id == name || like.split_whitespace().any(|l| l == name);
        // Enterprise Linux also calls itself like Fedora, so it goes first.
        let families =
            [("rhel", "el"), ("fedora", "fedora"), ("debian", "debian"), ("arch", "arch")];
        let family = families.iter().find(|(name, _)| is(name)).map(|(_, f)| f.to_string());
        Os { family: family.unwrap_or(id), version: get("VERSION_ID") }
    }

    fn of(image: &Path) -> Result<Self> {
        let p = image.join("usr/lib/os-release");
        let text = fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        Ok(Self::parse(&text))
    }

    fn fits(&self, w: &When) -> bool {
        // 10 is for 10.3 as well.
        let version = |v: &str| {
            self.version.strip_prefix(v).is_some_and(|r| r.is_empty() || r.starts_with('.'))
        };
        w.family.as_ref().is_none_or(|f| *f == self.family)
            && w.version.as_deref().is_none_or(version)
            && w.arch.as_ref().is_none_or(|a| a == std::env::consts::ARCH)
    }
}

impl Set {
    pub fn name(&self) -> String {
        [&self.replace[..], &self.packages, &self.optional].concat().join(" ")
    }

    fn check(&self) -> Result<()> {
        let names = [&self.packages, &self.optional, &self.replace, &self.enable, &self.repos];
        for n in names.into_iter().flatten() {
            if n.is_empty() || n.starts_with(['-', '/']) || n.contains([',', '\n']) {
                bail!("bad name `{n}`");
            }
        }
        Ok(())
    }
}

impl Platform {
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }

    /// Like systemd does it: by name, /etc before /run before /usr/lib, and a link to /dev/null
    /// or an empty file turns one off.
    pub fn load(image: &Image) -> Result<Self> {
        let dirs = [image.root.join("usr/lib"), "/run".into(), "/etc".into()];
        let mut files: BTreeMap<OsString, PathBuf> = BTreeMap::new();
        for d in dirs {
            let Ok(rd) = fs::read_dir(d.join(DIR)) else { continue };
            for e in rd {
                let e = e?;
                if e.path().extension().is_some_and(|x| x == "toml") {
                    files.insert(e.file_name(), e.path());
                }
            }
        }
        let mut all = Platform::default();
        if files.is_empty() {
            return Ok(all);
        }
        let os = match Os::of(&image.root) {
            Ok(os) => os,
            Err(e) => {
                eprintln!("warning: ignoring {DIR}: {e:#}");
                return Ok(all);
            }
        };
        for (name, p) in files {
            // One bad file is no reason to go without the others, or without what people asked for.
            match fs::read_to_string(&p).map_err(Into::into).and_then(|t| Self::parse(&t, &os)) {
                Ok(one) if one.is_empty() => {}
                Ok(one) => {
                    all.files.push(name.to_string_lossy().into_owned());
                    all.sets.extend(one.sets);
                    all.repos.extend(one.repos);
                }
                Err(e) => eprintln!("warning: ignoring {}: {e:#}", p.display()),
            }
        }
        Ok(all)
    }

    fn parse(text: &str, os: &Os) -> Result<Self> {
        let file: File = toml::from_str(text)?;
        let sets: Vec<_> = file.set.into_iter().filter(|s| os.fits(&s.when)).collect();
        sets.iter().try_for_each(Set::check)?;
        let mut repos = BTreeMap::new();
        for (id, keys) in file.repo {
            if !sets.iter().any(|s| s.repos.contains(&id)) {
                continue;
            }
            if !id.chars().all(|c| c.is_ascii_alphanumeric() || "-_.:".contains(c)) {
                bail!("bad repository `{id}`");
            }
            let mut repo = Repo::new();
            for (k, v) in keys {
                let v = match v {
                    toml::Value::String(s) => s,
                    toml::Value::Integer(n) => n.to_string(),
                    toml::Value::Boolean(b) => b.to_string(),
                    _ => bail!("`{k}` for repository {id} is not text"),
                };
                if v.contains('\n') || k.contains(['\n', '=', '[']) {
                    bail!("bad `{k}` for repository {id}");
                }
                repo.insert(k, v);
            }
            repos.insert(id, repo);
        }
        Ok(Platform { files: Vec::new(), sets, repos })
    }

    /// Runs in the build, before anything else changes the image. Returns what did not work.
    pub fn install(
        &self,
        job: &Job,
        db: &dyn Database,
        solver: &dyn Solver,
    ) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        let sets: Vec<_> =
            self.sets.iter().filter(|s| s.when.installed.iter().all(|p| db.provides(p))).collect();
        for set in sets {
            let was = db.installed()?;
            let mut files = Vec::new();
            let mut failed = Vec::new();
            let done = self
                .add_repos(set, solver, &mut files)
                .and_then(|()| install_set(set, job, db, solver, &mut notes, &mut failed));
            for f in files {
                let _ = fs::remove_file(f);
            }
            if let Err(e) = done {
                // Some of it may be there, from an earlier transaction than the one that failed.
                let partly = if db.installed()? == was { "" } else { "parts of " };
                failed.push((format!("{partly}{}", set.name()), e));
            }
            for (what, e) in failed {
                if job.cache_only {
                    return Err(e);
                }
                // Without a network, nothing says that it would not work later. The whole build
                // fails then, and is tried again.
                solver.online().with_context(|| format!("{e:#}"))?;
                eprintln!("warning: without {what}: {e:#}");
                notes.push(format!("without {what}"));
            }
        }
        Ok(notes)
    }

    fn add_repos(&self, set: &Set, solver: &dyn Solver, files: &mut Vec<PathBuf>) -> Result<()> {
        for id in &set.repos {
            let Some(keys) = self.repos.get(id) else { continue };
            for (rel, text) in solver.repo(&format!("sysext-platform-{id}"), id, keys)? {
                let p = Path::new("/etc").join(rel);
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(&p, text)?;
                files.push(p);
            }
        }
        Ok(())
    }
}

fn install_set(
    set: &Set,
    job: &Job,
    db: &dyn Database,
    solver: &dyn Solver,
    notes: &mut Vec<String>,
    failed: &mut Vec<(String, Error)>,
) -> Result<()> {
    let o = Options {
        refresh: job.refresh,
        cache_only: job.cache_only,
        extra: solver.with_repos(&set.repos),
    };
    if !set.repos.is_empty() {
        solver.repos_added(&o)?;
    }
    let was = db.installed()?;
    let replace: Vec<_> = was
        .keys()
        .map(|k| package_name(k))
        .filter(|n| set.replace.iter().any(|p| glob(p, n)))
        .map(str::to_string)
        .collect();
    if !replace.is_empty() {
        solver.sync(&o, &replace)?;
    }

    let locked = db.installed()?;
    // The person at the machine has the last word.
    let wanted = |v: &[String]| -> Vec<String> {
        let not = &job.request.override_remove;
        v.iter().filter(|p| !not.contains(p) && !db.provides(p)).cloned().collect()
    };
    let (packages, optional) = (wanted(&set.packages), wanted(&set.optional));
    let all = [&packages[..], &optional].concat();
    if !all.is_empty() {
        if let Err(e) = solver.install(&o, &all, &locked) {
            if optional.is_empty() || db.installed()? != locked {
                return Err(e);
            }
            eprintln!("{e:#}; installing what is optional separately");
            if !packages.is_empty() {
                solver.install(&o, &packages, &locked)?;
            }
            for p in optional {
                let was = db.installed()?;
                if let Err(e) = solver.install(&o, std::slice::from_ref(&p), &locked) {
                    if db.installed()? != was {
                        return Err(e);
                    }
                    failed.push((p, e));
                }
            }
        }
    }
    let now = db.installed()?;
    if let Some((k, _)) = locked
        .iter()
        .find(|(k, v)| now.get(*k) != Some(v) && (now.contains_key(*k) || !db.disappeared(k)))
    {
        bail!("{k} belongs to the base image but the packages for the platform change it");
    }

    for u in set.enable.iter().filter(|_| !set.packages.iter().any(|p| !db.provides(p))) {
        // The same as in a scriptlet: only the links are made.
        let mut c = Command::new("systemctl");
        c.args(["enable", u]).env("SYSTEMD_OFFLINE", "1");
        if run_step(&format!("Enabling {u}"), c).is_err() {
            notes.push(format!("{u} not enabled"));
        }
    }
    for p in set.expect.iter().filter(|p| !Path::new(p).exists()) {
        eprintln!("warning: {p} is expected on this platform, and not there");
        notes.push(format!("no {p}"));
    }
    Ok(())
}

/// `*` stands for any number of characters, everything else for itself.
fn glob(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((start, rest)) => name.strip_prefix(start).is_some_and(|name| {
            (0..=name.len()).any(|i| name.is_char_boundary(i) && glob(rest, &name[i..]))
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"
[[set]]
when = { family = "fedora" }
packages = ["speakersafetyd"]
enable = ["speakersafetyd.service"]

[[set]]
when = { family = "el", version = "10" }
repos = ["epel"]
packages = ["speakersafetyd"]

[[set]]
when = { family = "el", installed = ["mesa-dri-drivers"] }
repos = ["copr"]
replace = ["mesa-*"]

[repo.epel]
metalink = "https://example.com/metalink?repo=epel-$releasever${stream:+s}&arch=$basearch"

[repo.copr]
priority = 50
"#;

    fn pick(os_release: &str) -> Platform {
        Platform::parse(FILE, &Os::parse(os_release)).unwrap()
    }

    #[test]
    fn sets_that_fit() {
        let kitten = "ID=\"almalinux\"\nID_LIKE=\"rhel centos fedora\"\nVERSION_ID=\"10\"\n";
        let p = pick(kitten);
        assert_eq!(p.sets.len(), 2);
        assert!(p.repos["epel"]["metalink"].contains("${stream:+s}"));
        assert_eq!(p.repos["copr"]["priority"], "50");
        assert_eq!(p, pick(&kitten.replace("\"10\"", "\"10.3\"")));
        assert_eq!(pick(&kitten.replace("\"10\"", "\"100\"")).sets.len(), 1);
        for fedora in ["ID=fedora\nVERSION_ID=45\n", "ID=fedora-remix\nID_LIKE=\"fedora\"\n"] {
            let p = pick(fedora);
            assert_eq!(p.sets[0].enable, ["speakersafetyd.service"]);
            assert!(p.sets.len() == 1 && p.repos.is_empty());
        }
        assert!(pick("ID=debian\nVERSION_ID=\"13\"\n").is_empty());
    }

    #[test]
    fn globs() {
        assert!(glob("mesa-*", "mesa-dri-drivers") && glob("*-libs", "mesa-libs"));
        assert!(glob("mesa-lib*-devel", "mesa-libGL-devel") && glob("a", "a"));
        assert!(!glob("mesa-*", "xmesa-x") && !glob("mesa", "mesa-x") && !glob("*-libs", "libs"));
    }

    #[test]
    fn bad_and_unknown() {
        let parse = |t: &str| Platform::parse(t, &Os::parse("ID=debian\n"));
        assert!(parse("[[set]]\npackages = [\"--nogpgcheck\"]\n").is_err());
        assert!(parse("[[set]]\nrepos = [\"a\"]\n[repo.a]\nx = \"1\\n[b]\"\n").is_err());
        assert_eq!(parse("[[set]]\nfuture = 1\nwhen.arch = \"none\"\n").unwrap().sets, []);
        assert!(parse("").unwrap().is_empty());
    }
}
