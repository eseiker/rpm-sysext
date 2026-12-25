use super::{transaction, Options, Solver};
use crate::db::{self, package_name, Pkgs};
use crate::platform::Repo;
use crate::util::*;
use anyhow::{bail, Result};
use std::path::Path;
use std::process::Command;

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
        if o.refresh {
            options.push("--refresh".into());
        }
        if o.cache_only {
            options.push("--cacheonly".into());
        }
        options.extend(o.extra.iter().chain(extra).cloned());
        transaction(what, &[self.program, verb], &options, args)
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

    fn swap(&self, o: &Options, gone: &[String], specs: &[String], locked: &Pkgs) -> Result<bool> {
        let extra = ["--setopt=clean_requirements_on_remove=False".into(), Self::lock(locked)];
        let what = sentence("Removing", gone) + &sentence(", installing", specs);
        if self.program == "dnf5" {
            let known = Command::new("dnf5").args(["do", "--help"]).output()?.status.success();
            if known {
                let mut args = vec!["--action=remove".to_string()];
                args.extend(gone.iter().cloned());
                args.push("--action=install".into());
                args.extend(specs.iter().cloned());
                self.run_raw(&what, "do", o, &extra, &args)?;
            }
            return Ok(known);
        }

        // The shell of dnf 4 can do it, but reports success whatever happens. Only use it for
        // requests that are easy to verify, which leaves out groups and patterns.
        let plain = |s: &String| {
            !s.starts_with(['@', '-', '#'])
                && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._+-:~^".contains(c))
        };
        if !gone.iter().chain(specs).all(plain) {
            return Ok(false);
        }
        let script = "/tmp/rpm-sysext.dnf";
        let lines = format!("remove {}\ninstall {}\nrun\n", gone.join(" "), specs.join(" "));
        std::fs::write(script, lines)?;
        self.run_raw(&what, "shell", o, &extra, &["--".into(), script.into()])?;
        let db = db::host()?;
        if let Some(k) = db.installed()?.keys().find(|k| gone.iter().any(|g| g == package_name(k)))
        {
            bail!("dnf did not remove {k}");
        }
        for s in specs {
            let there = match db.is_package_file(s) && Path::new(s).exists() {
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
