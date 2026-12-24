//! On-disk state: the requested package set and the generations built from it.
use crate::next::NextImage;
use crate::platform::Platform;
use anyhow::{Context, Result};
use nix::fcntl::{Flock, FlockArg};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The name of this program here, after the package database: `rpm-sysext`, `pacman-sysext` or
/// `dpkg-sysext`. Also the name of the merged extension, which systemd derives from the link.
pub fn tool() -> &'static str {
    static TOOL: OnceLock<&str> = OnceLock::new();
    TOOL.get_or_init(|| crate::db::host().map_or("rpm-sysext", |d| d.tool()))
}

pub const EXTENSIONS: &str = "/var/lib/extensions";

pub fn root(p: &str) -> PathBuf {
    Path::new("/var/lib").join(tool()).join(p)
}

/// What the user asked for. This is the only input of a build besides the base image.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Request {
    pub packages: Vec<String>,
    /// Package name -> file name below `local/`.
    pub local: BTreeMap<String, String>,
    pub override_remove: Vec<String>,
    pub override_replace: Vec<String>,
    /// Extra solver options that later rebuilds need too (`--enablerepo`, `--setopt`, ...).
    #[serde(alias = "dnf_options")]
    pub solver_options: Vec<String>,
}

impl Request {
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
            && self.local.is_empty()
            && self.override_remove.is_empty()
            && self.override_replace.is_empty()
    }
    pub fn load() -> Result<Self> {
        read_json(&root("request.json")).map(Option::unwrap_or_default)
    }
    pub fn save(&self) -> Result<()> {
        write_json(&root("request.json"), self)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PkgDiff {
    /// name.arch -> evr
    pub added: BTreeMap<String, String>,
    pub removed: BTreeMap<String, String>,
    /// name.arch -> (base evr, layer evr)
    pub changed: BTreeMap<String, (String, String)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum EtcEntry {
    Dir,
    File { sha256: String },
    Link { target: String },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub id: u64,
    pub created: i64,
    /// Also written into the layer itself, to recognise which one is merged.
    pub build: String,
    pub base_id: String,
    pub base_name: String,
    pub request: Request,
    pub platform: Platform,
    pub packages: PkgDiff,
    /// Requests the base image already satisfies.
    pub inactive: Vec<String>,
    /// What did not work out although the build did.
    pub notes: Vec<String>,
    /// Paths relative to /etc that the layer created.
    pub etc: BTreeMap<String, EtcEntry>,
    /// Unit name -> owning package (nevra), for units shipped by the layer.
    pub units: BTreeMap<String, String>,
    pub tmpfiles: Vec<String>,
    /// Files that running daemons have to be told about -> owning package.
    pub udev_rules: BTreeMap<String, String>,
    pub polkit: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub current: Option<u64>,
    pub next_id: u64,
    /// The layer built ahead for an image that has not booted yet.
    pub prepared: Option<Prepared>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Prepared {
    pub image: NextImage,
    pub id: u64,
}

/// Records in /etc itself which generation it matches. Every bootc deployment has its own
/// /etc, so after an image rollback this differs from what `State` in the shared /var says.
fn etc_mark() -> PathBuf {
    Path::new("/etc").join(tool()).join("generation")
}

impl State {
    pub fn load() -> Result<Self> {
        read_json(&root("state.json")).map(Option::unwrap_or_default)
    }
    pub fn save(&self) -> Result<()> {
        write_json(&root("state.json"), self)
    }
    pub fn current_manifest(&self) -> Result<Option<Manifest>> {
        self.current.map(load_generation).transpose()
    }
    /// The generation whose files are in /etc.
    pub fn etc_manifest(&self) -> Result<Option<Manifest>> {
        let Ok(build) = fs::read_to_string(etc_mark()) else { return self.current_manifest() };
        Ok(generations()?.into_iter().find(|m| m.build == build.trim()))
    }
}

pub fn mark_etc(m: Option<&Manifest>) -> Result<()> {
    let p = etc_mark();
    let dir = p.parent().unwrap();
    if let Some(m) = m {
        fs::create_dir_all(dir)?;
        fs::write(&p, format!("{}\n", m.build))?;
        crate::util::restorecon(&[dir.to_string_lossy().into(), p.to_string_lossy().into()]);
    } else if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    Ok(())
}

pub fn gen_dir(id: u64) -> PathBuf {
    root("generations").join(id.to_string())
}

/// The layer is an image, or a plain directory where the base image has no mkfs.erofs. Newer
/// versions of systemd take the name of the extension from here and not from the link to it.
/// Layers from before 0.6 are called `layer`.
pub fn layer(id: u64) -> PathBuf {
    let dir = gen_dir(id);
    let names = [format!("{}.raw", tool()), tool().into(), "layer.raw".into(), "layer".into()];
    let found = names.iter().map(|n| dir.join(n)).find(|p| p.exists());
    found.unwrap_or_else(|| dir.join(tool()))
}

pub fn load_generation(id: u64) -> Result<Manifest> {
    read_json(&gen_dir(id).join("manifest.json"))?
        .with_context(|| format!("generation {id} does not exist"))
}

/// All complete generations, newest first.
pub fn generations() -> Result<Vec<Manifest>> {
    let mut out = Vec::new();
    let dir = root("generations");
    if dir.is_dir() {
        for e in fs::read_dir(dir)? {
            if let Some(m) = read_json::<Manifest>(&e?.path().join("manifest.json"))? {
                out.push(m);
            }
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.id));
    Ok(out)
}

/// The line in the extension-release file that tells which build a merged layer is.
pub fn build_key() -> String {
    format!("{}_BUILD=", tool().to_uppercase().replace('-', "_"))
}

/// The generation merged right now, which differs from the current one after `--staged`.
pub fn merged_generation() -> Result<Option<Manifest>> {
    let rel = format!("/usr/lib/extension-release.d/extension-release.{}", tool());
    let Ok(text) = fs::read_to_string(rel) else { return Ok(None) };
    let build = text.lines().find_map(|l| l.strip_prefix(&build_key()));
    Ok(generations()?.into_iter().find(|m| Some(m.build.as_str()) == build))
}

pub fn read_json<T: DeserializeOwned>(p: &Path) -> Result<Option<T>> {
    match fs::read(p) {
        Ok(b) => Ok(Some(
            serde_json::from_slice(&b).with_context(|| format!("parsing {}", p.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Atomic replace, so a crash never leaves a half-written state file.
pub fn write_json<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    let tmp = p.with_extension("json.tmp");
    let f = fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
    serde_json::to_writer_pretty(&f, v)?;
    f.sync_all()?;
    fs::rename(&tmp, p).with_context(|| format!("replacing {}", p.display()))
}

pub fn lock() -> Result<Flock<fs::File>> {
    fs::create_dir_all(root(""))?;
    let f = fs::File::create(root("lock"))?;
    let f = match Flock::lock(f, FlockArg::LockExclusiveNonblock) {
        Ok(l) => return Ok(l),
        Err((f, _)) => f,
    };
    eprintln!("Waiting for another {} transaction to finish...", tool());
    Flock::lock(f, FlockArg::LockExclusive).map_err(|(_, e)| e).context("locking")
}
