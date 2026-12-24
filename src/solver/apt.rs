//! Debian and derivatives.
use super::{transaction, Options, Solver, CONFIG};
use crate::db::{package_name, Pkgs};
use crate::sandbox::Image;
use crate::util::*;
use anyhow::Result;
use std::fs;
use std::path::Path;
use std::process::Command;

pub struct Apt;

/// Container images make apt forget everything it downloads. Also, nobody reads changelogs here.
const OVERRIDES: &str = r#"
#clear DPkg::Post-Invoke;
#clear DPkg::Pre-Install-Pkgs;
#clear APT::Post-Invoke;
#clear APT::Update::Post-Invoke;
Acquire::IndexTargets::deb-src::Sources::DefaultEnabled "false";
APT::Keep-Downloaded-Packages "true";
APT::Get::Assume-Yes "true";
Dpkg::Options { "--force-confdef"; "--force-confold"; };
Dpkg::Use-Pty "false";
"#;

impl Apt {
    fn run(&self, verb: &str, o: &Options, extra: &[String], specs: &[String]) -> Result<()> {
        let mut options = extra.to_vec();
        if o.cache_only {
            options.push("--no-download".into());
        }
        options.extend(o.extra.iter().cloned());
        let args: Vec<_> = std::iter::once("--".into()).chain(specs.iter().cloned()).collect();
        transaction(&["apt-get", verb], &options, &args)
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

    fn prepare(&self, o: &Options, _image: &Image, _base_id: &str) -> Result<()> {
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
        if !o.cache_only && transaction(&["apt-get", "update"], &[], &[]).is_err() {
            // One dead repository is no reason to stop. If it matters, installing fails.
            eprintln!("warning: some package lists could not be updated");
        }
        Ok(())
    }

    fn remove(&self, o: &Options, specs: &[String]) -> Result<()> {
        self.run("remove", o, &[], specs)
    }

    fn update(&self, o: &Options, names: &[String]) -> Result<()> {
        Self::unlock()?;
        self.run("install", o, &["--only-upgrade".into()], names)
    }

    fn replace(&self, o: &Options, files: &[String]) -> Result<()> {
        Self::unlock()?;
        self.run("install", o, &["--allow-downgrades".into()], files)
    }

    fn install(&self, o: &Options, specs: &[String], locked: &Pkgs) -> Result<()> {
        Self::lock(locked)?;
        self.run("install", o, &["--no-remove".into()], specs)
    }

    fn swap(&self, o: &Options, gone: &[String], specs: &[String], locked: &Pkgs) -> Result<bool> {
        Self::lock(locked)?;
        let gone = gone.iter().map(|g| format!("{g}-"));
        self.run("install", o, &[], &specs.iter().cloned().chain(gone).collect::<Vec<_>>())?;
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
        run(Command::new("apt-get").arg("update"))
    }
}
