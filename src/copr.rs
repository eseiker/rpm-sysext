//! COPR support without dnf's plugin, which minimal images do not ship. The files written
//! are the ones `dnf copr` would write, so both can manage them.
use crate::util::*;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

const DEFAULT_HUB: &str = "copr.fedorainfracloud.org";
const REPOS: &str = "/etc/yum.repos.d";

pub struct Project {
    hub: String,
    /// `user`, or `@group`
    owner: String,
    name: String,
}

#[derive(Deserialize)]
struct Info {
    chroot_repos: BTreeMap<String, String>,
}

impl Project {
    /// `owner/project`, `@group/project`, or either with a leading `hub/`.
    pub fn parse(s: &str) -> Result<Self> {
        let s = s.trim_start_matches("https://").trim_end_matches('/');
        let parts: Vec<&str> = s.split('/').collect();
        let (hub, owner, name) = match parts[..] {
            [o, n] => (DEFAULT_HUB, o, n),
            [h, o, n] if h.contains('.') => (h, o, n),
            _ => bail!("`{s}` is not a COPR project; use OWNER/PROJECT or @GROUP/PROJECT"),
        };
        let ok = |x: &str| {
            !x.is_empty()
                && !x.starts_with(['.', '-'])
                && x.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c))
        };
        if !ok(hub) || !ok(owner.strip_prefix('@').unwrap_or(owner)) || !ok(name) {
            bail!("`{s}` is not a valid COPR project name");
        }
        Ok(Project { hub: hub.into(), owner: owner.into(), name: name.into() })
    }

    fn file(&self) -> PathBuf {
        let owner = match self.owner.strip_prefix('@') {
            Some(g) => format!("group_{g}"),
            None => self.owner.clone(),
        };
        format!("{REPOS}/_copr:{}:{owner}:{}.repo", self.hub, self.name).into()
    }

    fn url_path(&self) -> String {
        match self.owner.strip_prefix('@') {
            Some(g) => format!("g/{g}/{}", self.name),
            None => format!("{}/{}", self.owner, self.name),
        }
    }
}

/// Build roots that fit this system, best first. COPR has several flavours for each
/// Enterprise Linux release, and projects usually only build for one of them.
fn candidates(id: &str, like: &str, name: &str, version: &str) -> Vec<String> {
    let major = version.split('.').next().unwrap_or(version);
    let el = |v: &[&str]| v.iter().map(|p| format!("{p}-{major}")).collect::<Vec<_>>();
    let is_el =
        matches!(id, "rhel" | "centos") || like.split(' ').any(|l| l == "rhel" || l == "centos");
    if !is_el {
        if name.to_lowercase().contains("rawhide") {
            return vec!["fedora-rawhide".into()];
        }
        return vec![format!("fedora-{major}")];
    }
    // Since 10, `epel` is built against CentOS Stream, ahead of the released minor version.
    // Before that it was another name for `rhel+epel`.
    let ahead = id == "centos" || name.to_lowercase().contains("kitten");
    let mut v = match id {
        "almalinux" if ahead => el(&[
            "alma-kitten+epel",
            "almalinux-kitten",
            "centos-stream+epel-next",
            "centos-stream",
        ]),
        "almalinux" => el(&["alma+epel", "almalinux"]),
        "centos" => el(&["centos-stream+epel-next", "centos-stream"]),
        _ => vec![],
    };
    v.extend(el(if ahead {
        &["epel", "rhel+epel", "rhel"]
    } else {
        &["rhel+epel", "epel", "rhel"]
    }));
    v
}

pub fn enable(spec: &str, chroot: Option<&str>, assumeyes: bool) -> Result<()> {
    let p = Project::parse(spec)?;
    let arch = std::env::consts::ARCH;
    let q = p.owner.replace('@', "%40");
    let api = format!("https://{}/api_3/project?ownername={q}&projectname={}", p.hub, p.name);
    let info: Info =
        serde_json::from_str(&fetch(&api).with_context(|| format!("looking up {spec}"))?)?;
    let suffix = format!("-{arch}");
    let available: Vec<&str> =
        info.chroot_repos.keys().filter_map(|k| k.strip_suffix(&suffix)).collect();
    let wanted = match chroot {
        Some(c) => vec![c.strip_suffix(&suffix).unwrap_or(c).to_string()],
        None => candidates(
            &os_release("ID").unwrap_or_default(),
            &os_release("ID_LIKE").unwrap_or_default(),
            &os_release("PRETTY_NAME").unwrap_or_default(),
            &os_release("VERSION_ID").unwrap_or_default(),
        ),
    };
    let Some(root) = wanted.iter().find(|w| available.contains(&w.as_str())) else {
        bail!(
            "{spec} has no {arch} builds for {}.\nIt builds for: {}\nTo use one of those anyway: \
             rpm-sysext copr enable {spec} CHROOT",
            wanted.join(" or "),
            if available.is_empty() {
                "nothing on this architecture".into()
            } else {
                available.join(", ")
            },
        );
    };
    println!("{spec}: using builds for {root} ({arch})");
    if !assumeyes {
        println!(
            "COPR packages are built by users, not by your distribution, and get root access \
             when they are installed. Enable this only if you trust {}.",
            p.owner
        );
        if !confirm("Enable?")? {
            bail!("aborted");
        }
    }
    let url = format!("https://{}/coprs/{}/repo/{root}/dnf.repo?arch={arch}", p.hub, p.url_path());
    let text = fetch(&url)?;
    if !text.trim_start().starts_with("[copr") {
        bail!("{url} did not return a repository file");
    }
    let f = p.file();
    fs::write(&f, text).with_context(|| format!("writing {}", f.display()))?;
    restorecon(&[f.to_string_lossy().into_owned()]);
    println!("Enabled in {}", f.display());
    if root.contains("epel") && !has_epel() {
        println!("Note: this is built against EPEL. If dependencies are missing: rpm-sysext install epel-release");
    }
    Ok(())
}

fn has_epel() -> bool {
    fs::read_dir(REPOS).is_ok_and(|mut d| {
        d.any(|e| e.is_ok_and(|e| e.file_name().to_string_lossy().starts_with("epel")))
    })
}

pub fn disable(spec: &str) -> Result<()> {
    let f = Project::parse(spec)?.file();
    let old = fs::read_to_string(&f).with_context(|| format!("{spec} is not enabled"))?;
    fs::write(&f, set_enabled(&old, false))?;
    println!("Disabled {spec}. Packages from it stay until the next rebuild that needs them.");
    Ok(())
}

pub fn remove(spec: &str) -> Result<()> {
    fs::remove_file(Project::parse(spec)?.file())
        .with_context(|| format!("{spec} is not enabled"))?;
    println!(
        "Removed {spec}. Uninstall the packages you got from it, or the next rebuild will fail."
    );
    Ok(())
}

fn set_enabled(repo: &str, on: bool) -> String {
    repo.lines()
        .map(|l| match l.split_once('=') {
            Some((k, _)) if k.trim() == "enabled" => format!("enabled={}\n", on as u8),
            _ => format!("{l}\n"),
        })
        .collect()
}

pub fn list() -> Result<()> {
    let mut found = Vec::new();
    for e in fs::read_dir(REPOS)? {
        let e = e?;
        let n = e.file_name().to_string_lossy().into_owned();
        let Some(rest) = n.strip_prefix("_copr:").and_then(|r| r.strip_suffix(".repo")) else {
            continue;
        };
        let [hub, owner, name] = rest.split(':').collect::<Vec<_>>()[..] else { continue };
        let owner = owner.strip_prefix("group_").map_or(owner.to_string(), |g| format!("@{g}"));
        let hub = if hub == DEFAULT_HUB { String::new() } else { format!("{hub}/") };
        let on = fs::read_to_string(e.path())?.lines().any(|l| l.replace(' ', "") == "enabled=1");
        found.push(format!("{hub}{owner}/{name}{}", if on { "" } else { " (disabled)" }));
    }
    found.sort();
    found.iter().for_each(|f| println!("{f}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let p = Project::parse("@copr/copr").unwrap();
        assert_eq!(
            p.file().to_str().unwrap(),
            "/etc/yum.repos.d/_copr:copr.fedorainfracloud.org:group_copr:copr.repo"
        );
        assert_eq!(p.url_path(), "g/copr/copr");
        assert_eq!(Project::parse("copr.example.org/a/b").unwrap().hub, "copr.example.org");
        for bad in ["a", "a/../b", "../x", "a/b?c", "a/b/c/d", "a/-b"] {
            assert!(Project::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn chroots() {
        let k =
            candidates("almalinux", "rhel centos fedora", "AlmaLinux Kitten 10 (Lion Cub)", "10");
        assert_eq!(k[0], "alma-kitten+epel-10");
        assert!(k.contains(&"epel-10".to_string()));
        assert_eq!(
            candidates("rocky", "rhel centos fedora", "Rocky", "10.1")[..2],
            ["rhel+epel-10", "epel-10"]
        );
        assert_eq!(
            candidates("centos", "rhel fedora", "CentOS Stream 10 (Coughlan)", "10")[2],
            "epel-10"
        );
        assert_eq!(
            candidates("fedora-asahi-remix", "fedora", "Fedora Linux Asahi Remix 44", "44"),
            ["fedora-44"]
        );
    }

    #[test]
    fn toggling() {
        assert_eq!(
            set_enabled("[a]\nenabled=1\nenabled_metadata=1\n", false),
            "[a]\nenabled=0\nenabled_metadata=1\n"
        );
    }
}
