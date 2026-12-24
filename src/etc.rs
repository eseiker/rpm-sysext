//! Moving /etc and /var from one generation to another without stepping on local changes.
use crate::state::*;
use crate::util::*;
use anyhow::{Context, Result};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::Path;
use walkdir::WalkDir;

pub fn describe(p: &Path) -> Result<EtcEntry> {
    let m = p.symlink_metadata()?;
    Ok(if m.is_dir() {
        EtcEntry::Dir
    } else if m.file_type().is_symlink() {
        EtcEntry::Link { target: fs::read_link(p)?.to_string_lossy().into_owned() }
    } else {
        EtcEntry::File { sha256: sha256(p)? }
    })
}

/// Is `p` still what a generation put there?
pub fn matches(p: &Path, e: &EtcEntry) -> Result<bool> {
    Ok(exists(p) && describe(p)? == *e)
}

/// Lines of `new` whose key (first colon-separated field) is not in `old`.
pub fn new_lines(old: &str, new: &str) -> String {
    let key = |l: &str| l.split(':').next().unwrap_or("").to_string();
    let have: BTreeSet<_> = old.lines().map(key).collect();
    new.lines()
        .filter(|l| !l.is_empty() && !have.contains(&key(l)))
        .map(|l| format!("{l}\n"))
        .collect()
}

/// Three-way transition: `old` is what we put there, `new` is what we want, and the host is
/// what the user made of it. The user wins, including when they deleted a file.
pub fn transition(
    etc: &Path,
    old: Option<&Manifest>,
    new: Option<&Manifest>,
) -> Result<Vec<String>> {
    let none = Default::default();
    let old = old.map_or(&none, |m| &m.etc);
    let (new_etc, src) = match new {
        Some(m) => (&m.etc, gen_dir(m.id).join("etc")),
        None => (&none, Default::default()),
    };
    // Children sort after their parents, so walk backwards to empty directories first.
    for (rel, e) in old.iter().rev().filter(|(r, _)| !new_etc.contains_key(*r)) {
        let p = etc.join(rel);
        if *e == EtcEntry::Dir {
            let _ = fs::remove_dir(&p);
        } else if matches(&p, e)? {
            fs::remove_file(&p)?;
        } else if exists(&p) {
            eprintln!("note: keeping modified {}", p.display());
        }
    }
    let mut created = Vec::new();
    for (rel, e) in new_etc {
        let p = etc.join(rel);
        let was = old.get(rel);
        if exists(&p) {
            let replace =
                *e != EtcEntry::Dir && was.is_some_and(|w| w != e) && matches(&p, was.unwrap())?;
            if !replace {
                continue;
            }
            let tmp = p.with_file_name(format!(
                ".{}.sysext-new",
                p.file_name().unwrap().to_string_lossy()
            ));
            copy_node(&src.join(rel), &tmp)?;
            fs::rename(&tmp, &p)?;
        } else {
            if was.is_some() && *e != EtcEntry::Dir {
                continue; // deleted by the user
            }
            if !p.parent().is_some_and(Path::is_dir) {
                continue;
            }
            copy_node(&src.join(rel), &p)?;
        }
        created.push(p.to_string_lossy().into_owned());
    }
    Ok(created)
}

/// Append users, groups and shells the generation needs. They are never removed again,
/// because files may still belong to them.
pub fn merge_lines(gen: u64) -> Result<()> {
    let Ok(rd) = fs::read_dir(gen_dir(gen).join("lines")) else { return Ok(()) };
    for e in rd {
        let e = e?;
        let dst = Path::new("/etc").join(e.file_name());
        let old = fs::read_to_string(&dst).unwrap_or_default();
        let add = new_lines(&old, &fs::read_to_string(e.path())?);
        if add.is_empty() {
            continue;
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&dst)
            .with_context(|| format!("opening {}", dst.display()))?;
        if !old.is_empty() && !old.ends_with('\n') {
            f.write_all(b"\n")?;
        }
        f.write_all(add.as_bytes())?;
    }
    Ok(())
}

/// Create missing /var entries. Existing data is never touched, and what is gone although
/// generation `old` had it too was deleted on purpose: think of the log files of a database.
pub fn populate_var(gen: u64, old: Option<u64>) -> Result<Vec<String>> {
    let old = old.filter(|o| *o != gen).map(|o| gen_dir(o).join("var"));
    let src = gen_dir(gen).join("var");
    let mut created = Vec::new();
    if src.is_dir() {
        for e in WalkDir::new(&src).min_depth(1).sort_by_file_name() {
            let e = e?;
            let rel = e.path().strip_prefix(&src)?;
            let dst = Path::new("/var").join(rel);
            let offered =
                !e.file_type().is_dir() && old.as_ref().is_some_and(|o| exists(&o.join(rel)));
            if !offered && !exists(&dst) && dst.parent().is_some_and(Path::is_dir) {
                copy_node(e.path(), &dst)?;
                created.push(dst.to_string_lossy().into_owned());
            }
        }
    }
    Ok(created)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_only_unknown_keys() {
        let old = "root:x:0:\nwheel:x:10:me\n";
        let new = "root:x:0:\nwheel:x:10:\napache:x:48:\n";
        assert_eq!(new_lines(old, new), "apache:x:48:\n");
        assert_eq!(new_lines("/bin/sh\n", "/bin/sh\n/bin/zsh\n"), "/bin/zsh\n");
    }

    fn manifest(files: &[(&str, &str)]) -> Manifest {
        let d = std::env::temp_dir().join(format!("rs-h-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let mut m = Manifest::default();
        for (p, c) in files {
            let f = d.join("x");
            fs::write(&f, c).unwrap();
            m.etc.insert(p.to_string(), describe(&f).unwrap());
        }
        m
    }

    #[test]
    fn removal_keeps_user_edits() {
        let etc = std::env::temp_dir().join(format!("rs-etc-{}", std::process::id()));
        fs::create_dir_all(&etc).unwrap();
        let old = manifest(&[("same", "a"), ("edited", "a")]);
        fs::write(etc.join("same"), "a").unwrap();
        fs::write(etc.join("edited"), "b").unwrap();
        fs::write(etc.join("foreign"), "c").unwrap();
        transition(&etc, Some(&old), None).unwrap();
        assert!(!etc.join("same").exists());
        assert_eq!(fs::read_to_string(etc.join("edited")).unwrap(), "b");
        assert!(etc.join("foreign").exists());
        // A file the user deleted is not brought back by a rebuild.
        transition(&etc, Some(&old), Some(&old)).unwrap();
        assert!(!etc.join("same").exists());
        fs::remove_dir_all(&etc).unwrap();
    }
}
