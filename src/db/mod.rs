//! The database of installed packages. It decides what the base image is, what a layer adds to
//! it and which package a file is from. The program that resolves dependencies and downloads
//! packages is a separate choice, see `solver`.
//!
//! The database has to be part of the layer, so that the host knows about layered packages, and
//! therefore below /usr.
use crate::sandbox::{Image, Layout};
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod dpkg;
mod pacman;
mod rpm;

pub use dpkg::LOG as DPKG_LOG;
pub use pacman::{built as pacman_built, db_path as pacman_path};

/// `name.arch` -> version
pub type Pkgs = BTreeMap<String, String>;

pub trait Database: Sync {
    /// What this program is called where this database is in use.
    fn tool(&self) -> &'static str;
    /// Is this the database of the running system?
    fn found(&self) -> bool;
    /// Hash of the database in an image, which identifies the image.
    fn identity(&self, image: &Image) -> Result<String>;
    /// In the sandbox: make sure that the database of the image is writable and in the layer.
    fn stage(&self, _image: &Image, _l: &Layout) -> Result<()> {
        Ok(())
    }
    /// On the host: a layer has been merged, or is going to be during boot, or the last one is
    /// gone.
    fn expose(&self, _layered: bool) -> Result<()> {
        Ok(())
    }

    fn installed(&self) -> Result<Pkgs>;
    /// Has this package (a key of `Pkgs`) gone although nobody removed it, because others have
    /// taken over all of its files?
    fn disappeared(&self, _key: &str) -> bool {
        false
    }
    /// Does an installed package satisfy this request? Patterns are left to the solver.
    fn provides(&self, spec: &str) -> bool;
    /// Only in the database: these packages are gone, and the ones in these files installed.
    fn record(&self, _gone: &[&str], _files: &[PathBuf]) -> Result<()> {
        bail!("not with this package manager")
    }
    /// The names of the installed packages behind these requests and of all that need them.
    fn with_dependents(&self, specs: &[String]) -> Result<BTreeSet<String>>;
    /// The package, with version, that a file is from.
    fn owner(&self, path: &Path) -> Result<Option<String>>;
    fn is_package_file(&self, path: &str) -> bool;
    /// (name, canonical file name) of a package file.
    fn identify(&self, file: &Path) -> Result<(String, String)>;
    /// Endings of the copies that are made of configuration files. The first ones are for new
    /// versions next to files that were edited, the others for old versions.
    fn copies(&self) -> (&'static [&'static str], &'static [&'static str]);
    /// Something in /etc that is not worth keeping?
    fn is_leftover(&self, name: &str) -> bool {
        let (new, old) = self.copies();
        new.iter().chain(old).any(|s| name.ends_with(s))
    }
    /// Paths in /var that belong to the package manager and not to a package.
    fn private_var(&self) -> &'static [&'static str];
}

/// Some distributions have the tools of others in their repositories, so look for a database
/// that is in use and not for programs.
pub fn host() -> Result<&'static dyn Database> {
    let known: [&'static dyn Database; 3] = [&rpm::Rpm, &pacman::Pacman, &dpkg::Dpkg];
    for db in known {
        if db.found() {
            return Ok(db);
        }
    }
    bail!("the base image has no package database (rpm and pacman: in /usr; dpkg: also in /var)")
}

/// What the image ships and nobody asked to change stays as it is.
pub fn check_locked(locked: &Pkgs, db: &dyn Database) -> Result<()> {
    let now = db.installed()?;
    for (k, v) in locked {
        if now.get(k) != Some(v) && (now.contains_key(k) || !db.disappeared(k)) {
            bail!(
                "{k} belongs to the base image but the transaction would change it; use `override`"
            );
        }
    }
    Ok(())
}

pub fn package_name(key: &str) -> &str {
    key.rsplit_once('.').map_or(key, |(n, _)| n)
}
