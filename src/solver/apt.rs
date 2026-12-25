//! Debian and derivatives.
use super::{transaction, Change, Options, Solver, CONFIG};
use crate::db::{package_name, Pkgs};
use crate::platform::Repo;
use crate::util::*;
use anyhow::{bail, Context, Result};
use std::fs;
use std::path::Path;
use std::process::Command;

pub struct Apt;

const METADATA: &str = "Downloading package lists";

/// Container images make apt forget everything it downloads. Also, nobody reads changelogs here.
const OVERRIDES: &str = r#"
#clear DPkg::Post-Invoke;
#clear DPkg::Pre-Install-Pkgs;
#clear APT::Post-Invoke;
#clear APT::Update::Post-Invoke;
Acquire::IndexTargets::deb-src::Sources::DefaultEnabled "false";
APT::Get::List-Cleanup "false";
APT::Keep-Downloaded-Packages "true";
APT::Get::Assume-Yes "true";
Dpkg::Options { "--force-confdef"; "--force-confold"; };
Dpkg::Use-Pty "false";
"#;

impl Apt {
    fn run(
        &self,
        what: &str,
        verb: &str,
        o: &Options,
        extra: &[String],
        specs: &[String],
    ) -> Result<()> {
        let mut options = extra.to_vec();
        if o.cache_only {
            options.push("--no-download".into());
        }
        options.extend(o.extra.iter().cloned());
        let args: Vec<_> = std::iter::once("--".into()).chain(specs.iter().cloned()).collect();
        transaction(&sentence(what, specs), &["apt-get", verb], &options, &args)
    }

    /// Make the version that the image has the only acceptable one, so that apt picks versions
    /// that fit the image or fails, instead of upgrading the image piecemeal.
    fn lock(locked: &Pkgs) -> Result<()> {
        let pin = |(k, v): (&String, &String)| {
            let name = package_name(k);
            format!("Package: {name}\nPin: version {v}\nPin-Priority: 1001\n\n")
        };
        let mut text: String = locked.iter().map(pin).collect();
        if let Ok(own) = fs::read_to_string("/etc/apt/preferences") {
            text += &own;
        }
        Ok(fs::write(format!("{CONFIG}/preferences"), text)?)
    }

    fn unlock() -> Result<()> {
        Self::lock(&Pkgs::new())
    }
}

impl Solver for Apt {
    fn program(&self) -> &'static str {
        "apt-get"
    }

    fn caches(&self) -> &'static [&'static str] {
        &["cache/apt/archives", "lib/apt/lists"]
    }

    fn private_var(&self) -> &'static [&'static str] {
        &["cache/apt", "lib/apt"]
    }

    fn is_repo_config(&self, rel: &str) -> bool {
        rel.starts_with("apt/")
    }

    fn prepare(&self, o: &Options, _base_id: &str) -> Result<()> {
        // apt reads the file in APT_CONFIG first and only then the ones in /etc, so to have the
        // last word, the directory with those has to be another one.
        let parts = Path::new(CONFIG).join("apt.conf.d");
        fs::create_dir_all(&parts)?;
        if let Ok(rd) = fs::read_dir("/etc/apt/apt.conf.d") {
            for e in rd {
                let e = e?;
                copy_node(&e.path(), &parts.join(e.file_name()))?;
            }
        }
        let log = format!("Dpkg::Options {{ \"--log={}\"; }};\n", crate::db::DPKG_LOG);
        fs::write(parts.join("zz-sysext"), format!("{OVERRIDES}{log}"))?;
        fs::write(
            Path::new(CONFIG).join("apt.conf"),
            format!(
                "Dir::Etc::parts \"{}\";\nDir::Etc::preferences \"{CONFIG}/preferences\";\n",
                parts.display()
            ),
        )?;
        Self::unlock()?;
        fs::create_dir_all("/var/cache/apt/archives/partial")?;
        fs::create_dir_all("/var/lib/apt/lists/partial")?;
        // Old lists point to packages that are gone, so there is no point in keeping them for a
        // while. This is quick when nothing has changed.
        self.repos_added(o)
    }

    fn repo(&self, name: &str, id: &str, keys: &Repo) -> Result<Vec<(String, String)>> {
        let suites = keys.get("Suites").with_context(|| format!("repository {id}: no Suites"))?;
        let mut source = String::new();
        if !keys.contains_key("Types") {
            source += "Types: deb\n";
        }
        for (k, v) in keys.iter().filter(|(k, _)| *k != "Priority") {
            source += &format!("{k}: {v}\n");
        }
        let mut files = vec![(format!("apt/sources.list.d/{name}.sources"), source)];
        if let Some(priority) = keys.get("Priority") {
            // Suites have two names, like trixie and stable.
            let pin = |s: &str, by: char| {
                format!("Package: *\nPin: release {by}={s}\nPin-Priority: {priority}\n\n")
            };
            let text = suites.split_whitespace().map(|s| pin(s, 'n') + &pin(s, 'a')).collect();
            files.push((format!("apt/preferences.d/{name}"), text));
        }
        Ok(files)
    }

    fn repos_added(&self, o: &Options) -> Result<()> {
        if !o.cache_only && transaction(METADATA, &["apt-get", "update"], &[], &[]).is_err() {
            // One dead repository is no reason to stop. If it matters, installing fails.
            eprintln!("warning: some package lists could not be updated");
        }
        Ok(())
    }

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()> {
        self.run("Removing", "remove", o, &[], specs)
    }

    fn update(&self, o: &Options, names: &[String]) -> Result<()> {
        Self::unlock()?;
        self.run("Updating", "install", o, &["--only-upgrade".into()], names)
    }

    fn replace(&self, o: &Options, files: &[String]) -> Result<()> {
        Self::unlock()?;
        self.run("Replacing", "install", o, &["--allow-downgrades".into()], files)
    }

    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()> {
        Self::lock(locked)?;
        self.run("Installing", "install", o, &["--no-remove".into()], specs)
    }

    fn change(&self, o: &Options, c: &Change, locked: &Pkgs) -> Result<bool> {
        Self::lock(locked)?;
        let gone = c.gone.iter().map(|g| format!("{g}-"));
        let all: Vec<_> = c.specs.iter().chain(&c.sync).cloned().chain(gone).collect();
        let extra: &[String] = if c.gone.is_empty() { &["--no-remove".into()] } else { &[] };
        self.run(
            if extra.is_empty() { "Changing" } else { "Installing" },
            "install",
            o,
            extra,
            &all,
        )?;
        Ok(true)
    }

    fn query(&self, verb: &'static str) -> Option<Vec<&'static str>> {
        Some(match verb {
            "search" => vec!["apt", "search"],
            "info" => vec!["apt", "show"],
            "list" => vec!["apt", "list"],
            _ => return None,
        })
    }

    fn refresh_metadata(&self) -> Result<()> {
        let mut c = Command::new("apt-get");
        c.arg("update");
        run_step(METADATA, c)
    }

    fn online(&self) -> Result<()> {
        // Images come with repositories that are gone, so one that answers is enough.
        let mut update = Command::new("apt-get");
        update.arg("update").env("APT_CONFIG", format!("{CONFIG}/apt.conf")).env("LC_ALL", "C");
        let said = String::from_utf8_lossy(&update.output()?.stdout).into_owned();
        if !said.lines().any(|l| l.starts_with("Hit:") || l.starts_with("Get:")) {
            bail!("no repository can be reached");
        }
        Ok(())
    }
}
