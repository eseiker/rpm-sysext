use super::{transaction, Change, Options, Solver};
use crate::db::{self, package_name, Pkgs};
use crate::platform::Repo;
use crate::util::*;
use anyhow::{bail, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

/// dnf 4 and dnf 5 agree on everything we need.
pub struct Dnf {
    pub program: &'static str,
}

impl Dnf {
    fn run(
        &self,
        what: &str,
        verb: &str,
        o: &Options,
        extra: &[String],
        specs: &[String],
    ) -> Result<()> {
        let args: Vec<_> = std::iter::once("--".into()).chain(specs.iter().cloned()).collect();
        self.run_raw(&sentence(what, specs), verb, o, extra, &args)
    }

    fn run_raw(
        &self,
        what: &str,
        verb: &str,
        o: &Options,
        extra: &[String],
        args: &[String],
    ) -> Result<()> {
        let mut options = vec!["-y".to_string(), "--setopt=keepcache=True".into()];
        if o.cache_only {
            options.push("--cacheonly".into());
        }
        options.extend(o.extra.iter().chain(extra).cloned());
        transaction(what, &[self.program, verb], &options, args)
    }

    /// What dnf has to say about the packages in the repositories.
    fn ask(&self, o: &Options, options: &[String], args: &[&str]) -> Result<String> {
        let file = "/tmp/rpm-sysext.found";
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &format!("exec \"$@\" >{file}"), "sh", self.program, "-y"]);
        c.args(o.cache_only.then_some("--cacheonly")).args(options).args(args);
        run_step("Looking for packages", c)?;
        Ok(std::fs::read_to_string(file)?)
    }

    /// The packages that `distro-sync` in dnf 5 would move to: for each one, the newest in the first
    /// repositories by priority that have it. None if a package is in no repository.
    fn preferred(&self, o: &Options, names: &[String]) -> Result<Option<Vec<String>>> {
        #[derive(serde::Deserialize)]
        struct Repository {
            id: String,
            priority: i64,
            repo_file_path: String,
        }
        if names.is_empty() {
            return Ok(Some(Vec::new()));
        }
        let repos = self.ask(o, &o.extra, &["repo", "info", "--json"])?;
        let mut levels = BTreeMap::<i64, Vec<String>>::new();
        for r in serde_json::from_str::<Vec<Repository>>(&repos)? {
            if !r.repo_file_path.is_empty() {
                levels.entry(r.priority).or_default().push(r.id);
            }
        }
        // `--repo` takes the place of these.
        let mut options = o.extra.clone();
        options.retain(|x| !x.starts_with("--enablerepo=") && !x.starts_with("--disablerepo="));
        let mut left: Vec<_> = db::host()?
            .installed()?
            .into_keys()
            .filter(|k| names.iter().any(|n| n == package_name(k)))
            .collect();
        let mut out = Vec::new();
        for ids in levels.values() {
            if left.is_empty() {
                break;
            }
            let repos = format!("--repo={}", ids.join(","));
            let mut args = vec!["repoquery", &repos, "--latest-limit=1"];
            args.extend(["--qf", "%{name}.%{arch} %{full_nevra}\\n"]);
            args.extend(left.iter().map(|k| package_name(k)));
            let found = self.ask(o, &options, &args)?;
            let found: BTreeMap<_, _> = found.lines().filter_map(|l| l.split_once(' ')).collect();
            left.retain(|k| match in_place_of(k, &found) {
                Some(package) => {
                    out.push(package.to_string());
                    false
                }
                None => true,
            });
        }
        Ok(left.is_empty().then_some(out))
    }

    /// Hide other versions of what the image has from the solver, so that it picks versions
    /// that fit the image or fails, instead of upgrading the image piecemeal.
    fn lock(locked: &Pkgs) -> String {
        let mut names: Vec<_> = locked.keys().map(|k| package_name(k)).collect();
        names.dedup();
        format!("--exclude={}", names.join(","))
    }
}

/// The package for `key` (name.arch). Between versions, one can turn into `noarch` or back.
fn in_place_of<'a>(key: &str, found: &BTreeMap<&str, &'a str>) -> Option<&'a str> {
    let (name, arch) = key.rsplit_once('.')?;
    let other = match arch {
        "noarch" => std::env::consts::ARCH,
        std::env::consts::ARCH => "noarch",
        _ => return found.get(key).copied(),
    };
    found.get(key).or_else(|| found.get(format!("{name}.{other}").as_str())).copied()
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

    fn prepare(&self, o: &Options, _base_id: &str) -> Result<()> {
        if o.refresh {
            // Unlike with `--refresh`, only the first one of several transactions asks again.
            let mut c = Command::new(self.program);
            c.args(["clean", "expire-cache"]).stdout(Stdio::null());
            run(&mut c)?;
        }
        Ok(())
    }

    fn repo(&self, name: &str, id: &str, keys: &Repo) -> Result<Vec<(String, String)>> {
        for e in std::fs::read_dir("/etc/yum.repos.d").into_iter().flatten() {
            let p = e?.path();
            let known = |t: String| t.lines().any(|l| l.trim() == format!("[{id}]"));
            if p.extension().is_some_and(|x| x == "repo")
                && std::fs::read_to_string(&p).is_ok_and(known)
            {
                return Ok(Vec::new());
            }
        }
        let mut text = format!("[{id}]\n");
        let defaults = [("name", id), ("enabled", "0"), ("gpgcheck", "1")];
        for (k, v) in defaults.into_iter().filter(|(k, _)| !keys.contains_key(*k)) {
            text += &format!("{k}={v}\n");
        }
        for (k, v) in keys {
            text += &format!("{k}={v}\n");
        }
        Ok(vec![(format!("yum.repos.d/{name}.repo"), text)])
    }

    fn with_repos(&self, ids: &[String]) -> Vec<String> {
        ids.iter().map(|id| format!("--enablerepo={id}")).collect()
    }

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()> {
        self.run(
            "Removing",
            "remove",
            o,
            &["--setopt=clean_requirements_on_remove=False".into()],
            specs,
        )
    }

    fn update(&self, o: &Options, names: &[String]) -> Result<()> {
        self.run("Updating", "upgrade", o, &[], names)
    }

    fn sync(&self, o: &Options, names: &[String]) -> Result<()> {
        // Without it, dnf skips what does not fit and reports success.
        self.run("Updating", "distro-sync", o, &["--best".into()], names)
    }

    fn replace(&self, o: &Options, files: &[String]) -> Result<()> {
        self.run("Replacing", "install", o, &["--allowerasing".into()], files)
    }

    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()> {
        self.run("Installing", "install", o, &[Self::lock(locked)], specs)
    }

    fn change(&self, o: &Options, c: &Change, locked: &Pkgs) -> Result<bool> {
        let Change { sync, gone, specs } = c;
        if sync.is_empty() && gone.is_empty() {
            self.install(o, specs, locked)?;
            return Ok(true);
        }
        let mut extra =
            vec!["--setopt=clean_requirements_on_remove=False".into(), Self::lock(locked)];
        let parts = [("updating", sync), ("removing", gone), ("installing", specs)];
        let parts = parts.iter().filter(|(_, names)| !names.is_empty());
        let mut what =
            parts.map(|(verb, names)| sentence(verb, names)).collect::<Vec<_>>().join(", ");
        what[..1].make_ascii_uppercase();
        if self.program == "dnf5" {
            let known = Command::new("dnf5").args(["do", "--help"]).output()?.status.success();
            if !known {
                return Ok(false);
            }
            // It cannot sync, but takes exact versions, older ones too.
            let Some(sync) = self.preferred(o, sync)? else {
                return Ok(false);
            };
            let mut args = Vec::new();
            for (action, names) in [("remove", gone), ("install", &[&sync[..], specs].concat())] {
                if !names.is_empty() {
                    args.push(format!("--action={action}"));
                    args.extend(names.iter().cloned());
                }
            }
            self.run_raw(&what, "do", o, &extra, &args)?;
            return Ok(true);
        }

        // The shell of dnf 4 can do it, but goes on without what it does not find, and reports
        // success whatever happens. So look for everything first, and check the result.
        let db = db::host()?;
        let is_file = |s: &str| db.is_package_file(s) && Path::new(s).exists();
        let plain = |s: &String| {
            !s.starts_with(['@', '-', '#'])
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._+-:~^".contains(c))
        };
        if !sync.iter().chain(gone).chain(specs).all(plain) {
            return Ok(false);
        }
        let (files, names): (Vec<_>, Vec<_>) = specs.iter().cloned().partition(|s| is_file(s));
        if !names.is_empty() {
            let mut args = vec!["repoquery", "--qf", "%{name}", "--"];
            args.extend(names.iter().map(String::as_str));
            let found = self.ask(o, &o.extra, &args)?;
            if let Some(s) = names.iter().find(|s| !found.lines().any(|l| l == *s)) {
                eprintln!("note: no package is called {s}");
                return Ok(false);
            }
        }
        if !sync.is_empty() {
            extra.push("--best".into());
        }
        // It only takes files as long as there is nothing else to do.
        let lines =
            [("install", &files), ("distro-sync", sync), ("remove", gone), ("install", &names)];
        let lines = lines.iter().filter(|(_, names)| !names.is_empty());
        let script: String = lines.map(|(c, names)| format!("{c} {}\n", names.join(" "))).collect();
        let file = "/tmp/rpm-sysext.dnf";
        std::fs::write(file, script + "run\n")?;
        self.run_raw(&what, "shell", o, &extra, &["--".into(), file.into()])?;
        if let Some(k) = db.installed()?.keys().find(|k| gone.iter().any(|g| g == package_name(k)))
        {
            bail!("dnf did not remove {k}");
        }
        for s in specs {
            let there = match is_file(s) {
                true => db.provides(&db.identify(Path::new(s))?.0),
                false => db.provides(s),
            };
            if !there {
                bail!("dnf did not install {s}");
            }
        }
        Ok(true)
    }

    fn query(&self, verb: &'static str) -> Option<Vec<&'static str>> {
        Some(vec![self.program, verb])
    }

    fn refresh_metadata(&self) -> Result<()> {
        let mut c = Command::new(self.program);
        c.args(["makecache", "--refresh"]);
        run_step("Downloading repository metadata", c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noarch_and_back() {
        let native = format!("a.{}", std::env::consts::ARCH);
        let found =
            BTreeMap::from([(native.as_str(), "a-2"), ("b.noarch", "b-2"), ("c.i686", "c-2")]);
        assert_eq!(in_place_of(&native, &found), Some("a-2"));
        assert_eq!(in_place_of("a.noarch", &found), Some("a-2"));
        let b = format!("b.{}", std::env::consts::ARCH);
        assert_eq!(in_place_of(&b, &found), Some("b-2"));
        assert_eq!(in_place_of("c.noarch", &found), None);
        assert_eq!(in_place_of("c.i686", &found), Some("c-2"));
    }
}
