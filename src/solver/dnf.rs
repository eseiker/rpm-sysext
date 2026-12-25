use super::{transaction, Change, Options, Solver};
use crate::db::{self, package_name, Pkgs};
use crate::platform::Repo;
use crate::util::*;
use anyhow::{bail, Result};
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

    /// The names of the packages that the repositories have for these.
    fn find(&self, o: &Options, specs: &[String]) -> Result<String> {
        let file = "/tmp/rpm-sysext.found";
        let mut c = Command::new("/bin/sh");
        c.args(["-c", &format!("exec \"$@\" >{file}"), "sh", self.program, "-y", "repoquery"]);
        if o.cache_only {
            c.arg("--cacheonly");
        }
        c.args(&o.extra).args(["--qf", "%{name}", "--"]).args(specs);
        run_step("Looking for packages", c)?;
        Ok(std::fs::read_to_string(file)?)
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
            // It has no action that goes back to an older version if a repository prefers that.
            if !known || !sync.is_empty() {
                return Ok(false);
            }
            let mut args = vec!["--action=remove".to_string()];
            args.extend(gone.iter().cloned());
            args.push("--action=install".into());
            args.extend(specs.iter().cloned());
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
            let found = self.find(o, &names)?;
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
