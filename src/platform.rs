//! What the platform (the hardware, or whoever boots this system) wants in the layer, next to what
//! was asked for by hand: files below `sysext-packages.d`, described in the README.
use crate::build::Job;
use crate::db::{check_locked, package_name, Database};
use crate::sandbox::Image;
use crate::solver::{Change, Options, Solver};
use crate::state::Request;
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
    pub repos: Vec<String>,
    pub packages: Vec<String>,
    /// Left out one by one if they cannot be installed.
    pub optional: Vec<String>,
    /// Packages of the image to take from the repositories instead.
    pub replace: Vec<String>,
    /// Package files next to the one that names them, whose contents the platform has put in place
    /// by itself, such as the kernel that runs: they only go into the package database.
    pub record: Vec<String>,
    /// Packages of the image that those stand in for. They leave the database, their files stay.
    pub unrecord: Vec<String>,
    /// Where the files in `record` are.
    #[serde(skip)]
    dir: PathBuf,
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
    /// The file that is going to be in the place of this one at the next start.
    next: Option<PathBuf>,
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
        [&self.replace[..], &self.packages, &self.optional, &self.record].concat().join(" ")
    }

    fn check(&self) -> Result<()> {
        let names = [
            &self.packages,
            &self.optional,
            &self.replace,
            &self.record,
            &self.unrecord,
            &self.enable,
            &self.repos,
        ];
        for n in names.into_iter().flatten() {
            if n.is_empty() || n.starts_with(['-', '/']) || n.contains([',', '\n']) {
                bail!("bad name `{n}`");
            }
        }
        if let Some(r) = self.record.iter().find(|r| r.contains('/')) {
            bail!("`{r}` is not next to this file");
        }
        Ok(())
    }

    /// Nothing to put into a layer, only something to know if there is one.
    fn is_record(&self) -> bool {
        !self.record.is_empty()
            && [&self.packages, &self.optional, &self.replace].iter().all(|v| v.is_empty())
    }

    /// Copy the files to record, before the sandbox hides them.
    pub fn keep_records(&self, work: &Path) -> Result<()> {
        for r in &self.record {
            let from = self.dir.join(r);
            fs::create_dir_all(work.join(RECORDS))?;
            fs::copy(&from, work.join(RECORDS).join(r))
                .with_context(|| format!("reading {}", from.display()))?;
        }
        Ok(())
    }

    pub fn write_records(&self, work: &Path, db: &dyn Database) -> Result<()> {
        if self.record.is_empty() {
            return Ok(());
        }
        let installed = db.installed()?;
        let names = installed.keys().map(|k| package_name(k));
        let gone: Vec<_> = names.filter(|n| self.unrecord.iter().any(|p| glob(p, n))).collect();
        let files: Vec<_> = self.record.iter().map(|r| work.join(RECORDS).join(r)).collect();
        db.record(&gone, &files).with_context(|| format!("recording {}", self.record.join(" ")))
    }
}

const RECORDS: &str = "records";

/// The files for an image by name, /etc before /run before /usr/lib.
fn files(image: &Path) -> Result<BTreeMap<OsString, PathBuf>> {
    let mut files = BTreeMap::new();
    for d in [image.join("usr/lib"), "/run".into(), "/etc".into()] {
        let Ok(rd) = fs::read_dir(d.join(DIR)) else { continue };
        for e in rd {
            let e = e?;
            if e.path().extension().is_some_and(|x| x == "toml") {
                files.insert(e.file_name(), e.path());
            }
        }
    }
    Ok(files)
}

/// The one that is going to be in the place of this file, if it is there already.
fn next_of(p: &Path) -> Option<PathBuf> {
    let file: File = toml::from_str(&fs::read_to_string(p).ok()?).ok()?;
    file.next.filter(|n| n.exists())
}

/// Will the files of the running system be others at the next start?
pub fn will_change() -> Result<bool> {
    let differs = |p: &PathBuf| next_of(p).is_some_and(|n| fs::read(n).ok() != fs::read(p).ok());
    Ok(files(Path::new("/"))?.values().any(differs))
}

impl Platform {
    /// A record alone takes no layer.
    pub fn is_empty(&self) -> bool {
        self.sets.iter().all(Set::is_record)
    }

    pub fn records(&self) -> Vec<&String> {
        self.sets.iter().flat_map(|s| &s.record).collect()
    }

    /// Like systemd does it: by name, /etc before /run before /usr/lib, and a link to /dev/null
    /// or an empty file turns one off. With `next`, as they are going to be at the next start.
    pub fn load(image: &Image, next: bool) -> Result<Self> {
        let mut files = files(&image.root)?;
        if next {
            files.values_mut().for_each(|p| *p = next_of(p).unwrap_or_else(|| p.clone()));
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
                Ok(one) if one.sets.is_empty() => {}
                Ok(mut one) => {
                    let dir = p.parent().unwrap();
                    one.sets.iter_mut().for_each(|s| s.dir = dir.into());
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

    /// The sets for what is installed. To be called before anything changes the image.
    pub fn sets(&self, db: &dyn Database) -> Vec<&Set> {
        self.sets.iter().filter(|s| s.when.installed.iter().all(|p| db.provides(p))).collect()
    }
}

/// The repositories of sets, set up in the sandbox for as long as the build needs them.
pub struct Repos<'a> {
    platform: &'a Platform,
    solver: &'a dyn Solver,
    /// By ID, the files that define them.
    files: BTreeMap<String, Vec<PathBuf>>,
}

impl<'a> Repos<'a> {
    pub fn new(platform: &'a Platform, solver: &'a dyn Solver) -> Self {
        Repos { platform, solver, files: BTreeMap::new() }
    }

    /// Returns the ones that are new.
    fn add(&mut self, set: &Set) -> Result<Vec<String>> {
        let new = set.repos.iter().filter(|id| !self.files.contains_key(*id));
        let new: Vec<_> = new.cloned().collect();
        for id in &new {
            let files = self.files.entry(id.clone()).or_default();
            let Some(keys) = self.platform.repos.get(id) else { continue };
            for (rel, text) in self.solver.repo(&format!("sysext-platform-{id}"), id, keys)? {
                let p = Path::new("/etc").join(rel);
                fs::create_dir_all(p.parent().unwrap())?;
                fs::write(&p, text)?;
                files.push(p);
            }
        }
        Ok(new)
    }

    fn remove(&mut self, ids: &[String]) {
        for f in ids.iter().filter_map(|id| self.files.remove(id)).flatten() {
            let _ = fs::remove_file(f);
        }
    }

    pub fn clear(&mut self) {
        self.remove(&self.files.keys().cloned().collect::<Vec<_>>());
    }

    /// With these repositories next to what `o` has.
    pub fn options(&self, o: &Options) -> Options {
        let ids: Vec<_> = self.files.keys().cloned().collect();
        Options { extra: [self.solver.with_repos(&ids), o.extra.clone()].concat(), ..*o }
    }
}

/// What a set comes down to on this image.
struct Wanted {
    replace: Vec<String>,
    packages: Vec<String>,
    optional: Vec<String>,
}

impl Set {
    fn wanted(&self, request: &Request, db: &dyn Database) -> Result<Wanted> {
        let installed = db.installed()?;
        let names = installed.keys().map(|k| package_name(k));
        let replace = names.filter(|n| self.replace.iter().any(|p| glob(p, n)));
        // The person at the machine has the last word.
        let not = &request.override_remove;
        let missing = |v: &[String]| -> Vec<String> {
            v.iter().filter(|p| !not.contains(p) && !db.provides(p)).cloned().collect()
        };
        Ok(Wanted {
            replace: replace.map(str::to_string).collect(),
            packages: missing(&self.packages),
            optional: missing(&self.optional),
        })
    }

    /// What is left to do when the packages are there.
    fn finish(&self, db: &dyn Database, notes: &mut Vec<String>) {
        for u in self.enable.iter().filter(|_| !self.packages.iter().any(|p| !db.provides(p))) {
            // The same as in a scriptlet: only the links are made.
            let mut c = Command::new("systemctl");
            c.args(["enable", u]).env("SYSTEMD_OFFLINE", "1");
            if run_step(&format!("Enabling {u}"), c).is_err() {
                notes.push(format!("{u} not enabled"));
            }
        }
        for p in self.expect.iter().filter(|p| !Path::new(p).exists()) {
            eprintln!("warning: {p} is expected on this platform, and not there");
            notes.push(format!("no {p}"));
        }
    }
}

/// The sets, what people want gone and what they want to have, in one transaction. Returns notes, or
/// None if something is left to do because that did not work or there is only one thing anyway.
pub fn install_at_once(
    sets: &[&Set],
    remove: &[String],
    specs: &[String],
    job: &Job,
    db: &dyn Database,
    solver: &dyn Solver,
    repos: &mut Repos,
) -> Result<Option<Vec<String>>> {
    let mut c = Change::default();
    let mut parts = usize::from(!remove.is_empty()) + usize::from(!specs.is_empty());
    if !remove.is_empty() {
        c.gone.extend(db.with_dependents(remove)?);
    }
    for s in sets {
        let w = s.wanted(&job.request, db)?;
        let packages = [w.packages, w.optional].concat();
        parts += usize::from(!w.replace.is_empty()) + usize::from(!packages.is_empty());
        c.sync.extend(w.replace);
        c.specs.extend(packages);
    }
    c.specs.extend(specs.iter().cloned());
    c.sync.retain(|p| !c.gone.contains(p));
    for v in [&mut c.sync, &mut c.specs] {
        v.sort();
        v.dedup();
    }
    if parts < 2 {
        return Ok(None);
    }

    let mut locked = db.installed()?;
    locked
        .retain(|k, _| ![&c.sync, &c.gone].iter().any(|v| v.iter().any(|n| n == package_name(k))));
    let mut all = || {
        for s in sets {
            repos.add(s)?;
        }
        let o = repos.options(&job.options());
        if !repos.files.is_empty() {
            solver.repos_added(&o)?;
        }
        solver.change(&o, &c, &locked)
    };
    match all() {
        Ok(true) => {
            check_locked(&locked, db)?;
            let mut notes = Vec::new();
            sets.iter().for_each(|s| s.finish(db, &mut notes));
            return Ok(Some(notes));
        }
        Err(e) if check_locked(&locked, db).is_ok() => eprintln!("{e:#}"),
        done => drop(done?),
    }
    eprintln!("note: this takes more than one transaction");
    repos.clear();
    Ok(None)
}

/// One after the other, so that one that fails does not get in the way of the others. Returns what
/// did not work.
pub fn install_in_steps(
    sets: &[&Set],
    job: &Job,
    db: &dyn Database,
    solver: &dyn Solver,
    repos: &mut Repos,
) -> Result<Vec<String>> {
    let mut notes = Vec::new();
    for set in sets {
        let was = db.installed()?;
        let mut failed = Vec::new();
        if let Err(e) = install_set(set, job, db, solver, repos, &mut notes, &mut failed) {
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

fn install_set(
    set: &Set,
    job: &Job,
    db: &dyn Database,
    solver: &dyn Solver,
    repos: &mut Repos,
    notes: &mut Vec<String>,
    failed: &mut Vec<(String, Error)>,
) -> Result<()> {
    let o = Options { refresh: job.refresh, cache_only: job.cache_only, extra: Vec::new() };
    let new = repos.add(set)?;
    let o = repos.options(&o);
    let ready = if new.is_empty() { Ok(()) } else { solver.repos_added(&o) };
    if let Err(e) = ready.and_then(|()| install_packages(set, job, db, solver, &o, failed)) {
        repos.remove(&new);
        return Err(e);
    }
    set.finish(db, notes);
    Ok(())
}

fn install_packages(
    set: &Set,
    job: &Job,
    db: &dyn Database,
    solver: &dyn Solver,
    o: &Options,
    failed: &mut Vec<(String, Error)>,
) -> Result<()> {
    let replace = set.wanted(&job.request, db)?.replace;
    if !replace.is_empty() {
        solver.sync(o, &replace)?;
    }
    let locked = db.installed()?;
    let Wanted { packages, optional, .. } = set.wanted(&job.request, db)?;
    let all = [&packages[..], &optional].concat();
    if all.is_empty() {
        return Ok(());
    }
    if let Err(e) = solver.install(o, &all, &locked) {
        if optional.is_empty() || db.installed()? != locked {
            return Err(e);
        }
        eprintln!("{e:#}; installing what is optional separately");
        if !packages.is_empty() {
            solver.install(o, &packages, &locked)?;
        }
        for p in optional {
            let was = db.installed()?;
            if let Err(e) = solver.install(o, std::slice::from_ref(&p), &locked) {
                if db.installed()? != was {
                    return Err(e);
                }
                failed.push((p, e));
            }
        }
    }
    check_locked(&locked, db)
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
    fn a_record_takes_no_layer() {
        let parse = |t: &str| Platform::parse(t, &Os::parse("ID=fedora\n")).unwrap();
        let record = "[[set]]\nrecord = [\"kernel-1.rpm\"]\nunrecord = [\"kernel\"]\n";
        let p = parse(record);
        assert!(p.is_empty() && p.records() == ["kernel-1.rpm"]);
        assert_ne!(p, parse(&record.replace("-1", "-2")));
        assert!(!parse(&format!("{record}[[set]]\npackages = [\"words\"]\n")).is_empty());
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
        assert!(parse("[[set]]\nrecord = [\"../a.rpm\"]\n").is_err());
    }
}
