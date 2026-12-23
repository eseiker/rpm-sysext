mod build;
mod copr;
mod db;
mod deploy;
mod etc;
mod sandbox;
mod solver;
mod state;
mod util;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use state::*;
use std::fs;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use util::*;

/// Layer RPM packages on bootc hosts, rpm-ostree style, using dnf and systemd-sysext.
#[derive(Parser)]
#[command(version, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args, Clone, Default)]
struct Tx {
    /// Assume yes; do not ask before applying
    #[arg(short = 'y', long)]
    assumeyes: bool,
    /// Resolve and show the result, then throw it away
    #[arg(short = 'n', long)]
    dry_run: bool,
    /// Do not merge now; use the new layer from the next boot
    #[arg(long)]
    staged: bool,
    /// Use only cached repository metadata and packages
    #[arg(short = 'C', long)]
    cache_only: bool,
}

#[derive(Args, Clone, Default)]
struct DnfOpts {
    /// Enable a repository (remembered for rebuilds)
    #[arg(long, value_name = "REPO")]
    enablerepo: Vec<String>,
    /// Disable a repository (remembered for rebuilds)
    #[arg(long, value_name = "REPO")]
    disablerepo: Vec<String>,
    /// Set a dnf option (remembered for rebuilds)
    #[arg(long, value_name = "KEY=VALUE")]
    setopt: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show layers, requested packages and overrides
    Status {
        #[arg(long)]
        json: bool,
        /// Also list dependencies
        #[arg(short, long)]
        verbose: bool,
    },
    /// Add packages: names, globs, @groups, provides, file paths, .rpm files or URLs
    #[command(visible_alias = "in")]
    Install {
        #[arg(required = true)]
        packages: Vec<String>,
        /// Remove these requested packages in the same transaction
        #[arg(long, value_name = "PKG")]
        uninstall: Vec<String>,
        /// Enable this COPR project first
        #[arg(long, value_name = "OWNER/PROJECT")]
        copr: Vec<String>,
        #[command(flatten)]
        dnf: DnfOpts,
        #[command(flatten)]
        tx: Tx,
    },
    /// Drop requested packages
    #[command(visible_aliases = ["remove", "rm", "erase"])]
    Uninstall {
        #[arg(required = true)]
        packages: Vec<String>,
        /// Add these packages in the same transaction
        #[arg(long, value_name = "PKG")]
        install: Vec<String>,
        #[command(flatten)]
        tx: Tx,
    },
    /// Rebuild the layer with the latest packages
    #[command(visible_aliases = ["update", "up"])]
    Upgrade {
        /// Only report whether updates are available (exit code 77 if there are none)
        #[arg(long)]
        check: bool,
        /// Run `bootc upgrade` first; the layer follows on the next boot
        #[arg(long)]
        bootc: bool,
        #[command(flatten)]
        tx: Tx,
    },
    /// Rebuild from scratch even if nothing changed
    Rebuild {
        #[command(flatten)]
        tx: Tx,
    },
    /// Remove or replace packages of the base image
    Override {
        #[command(subcommand)]
        cmd: OverrideCmd,
    },
    /// Go back to the previous generation, or to a given one
    Rollback {
        generation: Option<u64>,
        #[arg(long)]
        staged: bool,
    },
    /// Drop all layered packages and overrides
    Reset {
        #[arg(short = 'y', long)]
        assumeyes: bool,
    },
    /// Merge a layer that was staged
    ApplyLive,
    /// Query package lists
    Db {
        #[command(subcommand)]
        cmd: DbCmd,
    },
    /// Delete old generations and cached data
    Cleanup {
        /// Delete all generations except the current one
        #[arg(short, long)]
        rollback: bool,
        /// Delete repository metadata and downloaded packages
        #[arg(short = 'm', long)]
        repomd: bool,
    },
    /// Manage COPR repositories
    Copr {
        #[command(subcommand)]
        cmd: CoprCmd,
    },
    /// Download current repository metadata
    #[command(visible_alias = "makecache")]
    RefreshMd,
    /// Search packages (dnf)
    #[command(disable_help_flag = true)]
    Search(Pass),
    /// Show package details (dnf)
    #[command(disable_help_flag = true)]
    Info(Pass),
    /// List packages (dnf)
    #[command(disable_help_flag = true, visible_alias = "ls")]
    List(Pass),
    /// Find what provides a file or capability (dnf)
    #[command(disable_help_flag = true, visible_alias = "whatprovides")]
    Provides(Pass),
    /// Query repositories (dnf)
    #[command(disable_help_flag = true)]
    Repoquery(Pass),
    /// List repositories (dnf)
    #[command(disable_help_flag = true)]
    Repolist(Pass),
    /// Set up boot integration and put this binary on PATH
    SelfInstall,
    /// Remove every layer and all traces of this tool
    SelfUninstall {
        #[arg(short = 'y', long)]
        assumeyes: bool,
    },
    #[command(hide = true)]
    Internal { what: String, arg: Option<String> },
}

#[derive(Args)]
struct Pass {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

#[derive(Subcommand)]
enum OverrideCmd {
    /// Hide base packages (and whatever depends on them)
    Remove {
        #[arg(required = true)]
        packages: Vec<String>,
        /// Add these packages in the same transaction
        #[arg(long, value_name = "PKG")]
        install: Vec<String>,
        #[command(flatten)]
        tx: Tx,
    },
    /// Replace base packages with the repository version, or with .rpm files or URLs
    Replace {
        #[arg(required = true)]
        packages: Vec<String>,
        #[command(flatten)]
        tx: Tx,
    },
    /// Undo overrides
    Reset {
        packages: Vec<String>,
        #[arg(short, long, conflicts_with = "packages", required_unless_present = "packages")]
        all: bool,
        #[command(flatten)]
        tx: Tx,
    },
}

#[derive(Subcommand)]
enum CoprCmd {
    /// Enable OWNER/PROJECT or @GROUP/PROJECT
    Enable {
        project: String,
        /// Use builds for this chroot, e.g. epel-10, instead of picking one
        chroot: Option<String>,
        #[arg(short = 'y', long)]
        assumeyes: bool,
    },
    /// Keep the repository configured but do not use it
    Disable { project: String },
    /// Delete the repository configuration
    Remove { project: String },
    /// List configured COPR repositories
    List,
}

#[derive(Subcommand)]
enum DbCmd {
    /// List packages in a generation (default: current)
    List { generation: Option<u64> },
    /// Compare two generations (default: previous and current)
    Diff { from: Option<u64>, to: Option<u64> },
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn need_root() -> Result<()> {
    if !nix::unistd::geteuid().is_root() {
        bail!("this needs root; try sudo");
    }
    Ok(())
}

fn passthrough(verb: &str, p: Pass) -> Result<()> {
    Err(Command::new(solver::host()?.program()).arg(verb).args(p.args).exec().into())
}

fn real_main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Status { json, verbose } => status(json, verbose),
        Cmd::Search(p) => passthrough("search", p),
        Cmd::Info(p) => passthrough("info", p),
        Cmd::List(p) => passthrough("list", p),
        Cmd::Provides(p) => passthrough("provides", p),
        Cmd::Repoquery(p) => passthrough("repoquery", p),
        Cmd::Repolist(p) => passthrough("repolist", p),
        Cmd::Db { cmd } => db(cmd),
        Cmd::Copr { cmd: CoprCmd::List } => copr::list(),
        cmd => {
            need_root()?;
            privileged(cmd)
        }
    }
}

fn privileged(cmd: Cmd) -> Result<()> {
    if let Cmd::Internal { what, arg } = &cmd {
        return match (what.as_str(), arg) {
            ("build", Some(d)) => build::main(Path::new(d)),
            ("base-id", _) => deploy::print_base_id(),
            ("boot-select", _) => deploy::boot_select(),
            ("boot-units", _) => deploy::boot_units(),
            ("rebuild-if-stale", _) => rebuild_if_stale(),
            _ => bail!("unknown internal command"),
        };
    }
    let _lock = lock()?;
    let mut r = Request::load()?;
    match cmd {
        Cmd::Install { packages, uninstall, copr, dnf, tx } => {
            for p in &copr {
                copr::enable(p, None, tx.assumeyes)?;
            }
            drop_requested(&mut r, &uninstall)?;
            add_options(&mut r, &dnf);
            add_requested(&mut r, &packages)?;
            transact(r, &tx, Mode::Change)
        }
        Cmd::Uninstall { packages, install, tx } => {
            drop_requested(&mut r, &packages)?;
            add_requested(&mut r, &install)?;
            transact(r, &tx, Mode::Change)
        }
        Cmd::Upgrade { check, bootc, tx } => {
            if bootc {
                run(Command::new("bootc").arg("upgrade"))?;
            }
            let tx = if check { Tx { dry_run: true, ..tx } } else { tx };
            transact(r, &tx, if check { Mode::Check } else { Mode::Upgrade })
        }
        Cmd::Rebuild { tx } => transact(r, &tx, Mode::Force),
        Cmd::Override { cmd } => match cmd {
            OverrideCmd::Remove { packages, install, tx } => {
                for p in packages {
                    push_unique(&mut r.override_remove, p);
                }
                add_requested(&mut r, &install)?;
                transact(r, &tx, Mode::Change)
            }
            OverrideCmd::Replace { packages, tx } => {
                for p in packages {
                    let spec = match import_rpm(&p)? {
                        Some((_, f)) => format!("{ROOT}/local/{f}"),
                        None => p,
                    };
                    push_unique(&mut r.override_replace, spec);
                }
                transact(r, &tx, Mode::Change)
            }
            OverrideCmd::Reset { packages, all, tx } => {
                if all {
                    r.override_remove.clear();
                    r.override_replace.clear();
                }
                for p in packages {
                    let n = r.override_remove.len() + r.override_replace.len();
                    r.override_remove.retain(|x| *x != p);
                    r.override_replace.retain(|x| *x != p && !x.ends_with(&format!("/{p}")));
                    if n == r.override_remove.len() + r.override_replace.len() {
                        bail!("no override for {p}");
                    }
                }
                transact(r, &tx, Mode::Change)
            }
        },
        Cmd::Rollback { generation, staged } => rollback(generation, !staged),
        Cmd::Reset { assumeyes } => {
            if !assumeyes && !confirm("Drop all layered packages and overrides?")? {
                bail!("aborted");
            }
            deploy::switch(None, true)?;
            Request::default().save()?;
            println!("Back to the plain base image.");
            Ok(())
        }
        Cmd::ApplyLive => deploy::switch(State::load()?.current, true),
        Cmd::Cleanup { rollback, repomd } => {
            if !rollback && !repomd {
                bail!("nothing to do; use --rollback or --repomd");
            }
            if repomd {
                for d in solver::host()?.caches() {
                    let _ = fs::remove_dir_all(root(d));
                }
            }
            if rollback {
                prune(0)?;
            }
            Ok(())
        }
        Cmd::Copr { cmd } => match cmd {
            CoprCmd::Enable { project, chroot, assumeyes } => {
                copr::enable(&project, chroot.as_deref(), assumeyes)
            }
            CoprCmd::Disable { project } => copr::disable(&project),
            CoprCmd::Remove { project } => copr::remove(&project),
            CoprCmd::List => copr::list(),
        },
        Cmd::RefreshMd => solver::host()?.refresh_metadata(),
        Cmd::SelfInstall => deploy::self_install(),
        Cmd::SelfUninstall { assumeyes } => {
            if !assumeyes && !confirm("Remove every layer and rpm-sysext itself?")? {
                bail!("aborted");
            }
            deploy::self_uninstall()
        }
        _ => unreachable!("handled before"),
    }
}

fn push_unique(v: &mut Vec<String>, s: String) {
    if !v.contains(&s) {
        v.push(s);
    }
}

fn add_options(r: &mut Request, d: &DnfOpts) {
    for (flag, vals) in
        [("enablerepo", &d.enablerepo), ("disablerepo", &d.disablerepo), ("setopt", &d.setopt)]
    {
        for v in vals {
            push_unique(&mut r.solver_options, format!("--{flag}={v}"));
        }
    }
}

/// Copy a local or remote package file into our store, so that rebuilds do not depend on the original.
fn import_rpm(spec: &str) -> Result<Option<(String, String)>> {
    let db = db::host()?;
    if !spec.ends_with(db.suffix()) {
        return Ok(None);
    }
    let dir = root("local");
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!(".incoming{}", db.suffix()));
    if spec.starts_with("https://") || spec.starts_with("http://") {
        run(curl().args(["--progress-bar", "-o"]).arg(&tmp).args(["--", spec]))?;
    } else {
        fs::copy(spec, &tmp).with_context(|| format!("reading {spec}"))?;
    }
    let (name, file) = db.identify(&tmp).with_context(|| format!("reading {spec}"))?;
    if file.contains('/') {
        bail!("{spec}: bad package name");
    }
    fs::rename(&tmp, dir.join(&file))?;
    Ok(Some((name, file)))
}

fn add_requested(r: &mut Request, specs: &[String]) -> Result<()> {
    for s in specs {
        if s.starts_with('-') {
            bail!("bad package name: {s}");
        }
        match import_rpm(s)? {
            Some((name, file)) => {
                r.packages.retain(|p| *p != name);
                r.local.insert(name, file);
            }
            None => push_unique(&mut r.packages, s.clone()),
        }
    }
    Ok(())
}

fn drop_requested(r: &mut Request, specs: &[String]) -> Result<()> {
    for s in specs {
        let n = r.packages.len();
        r.packages.retain(|p| p != s);
        if r.local.remove(s).is_none() && n == r.packages.len() {
            let layered = State::load()?.current_manifest()?.is_some_and(|m| {
                m.packages.added.keys().any(|k| k.rsplit_once('.').is_some_and(|(n, _)| n == s))
            });
            if layered {
                bail!("{s} was not requested; it is a dependency of something that was");
            }
            bail!(
                "{s} is not layered (to hide a base package use `rpm-sysext override remove {s}`)"
            );
        }
    }
    Ok(())
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Change,
    Upgrade,
    Check,
    Force,
}

fn transact(req: Request, tx: &Tx, mode: Mode) -> Result<()> {
    let mut st = State::load()?;
    let current = st.current_manifest()?;
    if req.is_empty() {
        if mode == Mode::Check {
            println!("No packages are layered.");
            std::process::exit(77);
        }
        if current.is_none() {
            println!("No packages are layered.");
            return Ok(());
        }
        if tx.dry_run {
            println!("Would go back to the plain base image.");
            return Ok(());
        }
        deploy::switch(None, !tx.staged)?;
        req.save()?;
        println!("Back to the plain base image.");
        return Ok(());
    }

    let work = root("work");
    if work.exists() {
        fs::remove_dir_all(&work).context("clearing the work directory")?;
    }
    fs::create_dir_all(&work)?;
    let done = build_and_apply(&req, tx, mode, &mut st, current.as_ref(), &work);
    let _ = fs::remove_dir_all(&work);
    done
}

fn build_and_apply(
    req: &Request,
    tx: &Tx,
    mode: Mode,
    st: &mut State,
    current: Option<&Manifest>,
    work: &Path,
) -> Result<()> {
    let job = build::Job {
        request: req.clone(),
        previous: current.cloned(),
        refresh: matches!(mode, Mode::Upgrade | Mode::Check) && !tx.cache_only,
        cache_only: tx.cache_only,
    };
    write_json(&work.join("job.json"), &job)?;
    let st_build =
        Command::new(std::env::current_exe()?).args(["internal", "build"]).arg(work).status()?;
    if !st_build.success() {
        bail!("the layer was not built; nothing changed");
    }
    let mut m: Manifest = read_json(&work.join("manifest.json"))?.context("no manifest")?;

    let same = current.is_some_and(|c| c.packages == m.packages && c.base_id == m.base_id);
    let empty = Default::default();
    println!();
    let changed = print_changes(current.map_or(&empty, |c| &c.packages), &m.packages);
    for p in &m.inactive {
        println!("Inactive request (the base image already has it): {p}");
    }
    if same && mode != Mode::Force {
        if mode == Mode::Check {
            println!("No updates available.");
            std::process::exit(77);
        }
        // The request may still differ, e.g. a dependency that is now wanted explicitly.
        if !tx.dry_run && current.is_some_and(|c| c.request == *req) {
            println!("Nothing to do.");
            return Ok(());
        }
    }
    if tx.dry_run {
        println!("Dry run: nothing was changed.");
        return Ok(());
    }
    if changed && !tx.assumeyes {
        if !std::io::stdin().is_terminal() {
            bail!("not a terminal; use -y to apply without asking");
        }
        if !confirm("Apply?")? {
            bail!("aborted; nothing changed");
        }
    }

    m.id = st.next_id.max(1);
    let g = gen_dir(m.id);
    if g.exists() {
        fs::remove_dir_all(&g)?;
    }
    fs::create_dir_all(&g)?;
    let layer = if work.join("layer.raw").exists() {
        ("layer.raw", "layer.raw")
    } else {
        ("image", "layer")
    };
    for (from, to) in [layer, ("etc", "etc"), ("lines", "lines"), ("var.new", "var")] {
        fs::rename(work.join(from), g.join(to)).with_context(|| format!("storing {to}"))?;
    }
    write_json(&g.join("manifest.json"), &m)?;
    st.next_id = m.id + 1;
    st.save()?;
    deploy::switch(Some(m.id), !tx.staged)?;
    req.save()?;
    prune(2)?;
    if tx.staged {
        println!(
            "Generation {} will be used from the next boot (or `rpm-sysext apply-live`).",
            m.id
        );
    } else {
        println!("Generation {} is live.", m.id);
    }
    Ok(())
}

fn rebuild_if_stale() -> Result<()> {
    if !deploy::is_stale() {
        return Ok(());
    }
    let _lock = lock()?;
    if !deploy::is_stale() {
        return Ok(());
    }
    let req = Request::load()?;
    let base = deploy::base_id()?;
    // Booted back into an image we already have a layer for?
    if let Some(m) = generations()?.iter().find(|m| m.base_id == base && m.request == req) {
        return deploy::switch(Some(m.id), true);
    }
    // Packages and metadata are usually still cached, so this mostly works offline and early.
    let tx = Tx { assumeyes: true, cache_only: true, ..Default::default() };
    if let Err(e) = transact(req.clone(), &tx, Mode::Force) {
        eprintln!("rebuilding from the cache failed ({e:#}); waiting for the network");
        run(Command::new("systemctl").args(["start", "network-online.target"]))?;
        transact(req, &Tx { cache_only: false, ..tx }, Mode::Force)?;
    }
    Ok(())
}

fn rollback(to: Option<u64>, live: bool) -> Result<()> {
    let st = State::load()?;
    let base = deploy::base_id()?;
    let target = match to {
        Some(id) => load_generation(id)?,
        None => generations()?
            .into_iter()
            .find(|m| m.base_id == base && st.current.map_or(true, |c| m.id < c))
            .context("no older generation for this base image")?,
    };
    if target.base_id != base {
        bail!("generation {} was built for another base image", target.id);
    }
    if let Some(c) = st.current_manifest()? {
        print_changes(&c.packages, &target.packages);
    }
    deploy::switch(Some(target.id), live)?;
    target.request.save()?;
    println!("Generation {} is {}.", target.id, if live { "live" } else { "staged" });
    Ok(())
}

/// Keep the current generation plus `keep` older ones per base image.
fn prune(keep: usize) -> Result<()> {
    let st = State::load()?;
    let mut per_base = std::collections::HashMap::<String, usize>::new();
    for m in generations()? {
        if Some(m.id) == st.current {
            continue;
        }
        let n = per_base.entry(m.base_id.clone()).or_default();
        *n += 1;
        if *n > keep {
            fs::remove_dir_all(gen_dir(m.id))?;
        }
    }
    // Saved package files that no remaining generation refers to.
    let mut used: Vec<String> = Vec::new();
    for r in generations()?.into_iter().map(|m| m.request).chain([Request::load()?]) {
        used.extend(r.local.into_values());
        used.extend(
            r.override_replace.into_iter().filter_map(|p| p.rsplit('/').next().map(Into::into)),
        );
    }
    if let Ok(rd) = fs::read_dir(root("local")) {
        for e in rd {
            let e = e?;
            if !used.contains(&e.file_name().to_string_lossy().into_owned()) {
                fs::remove_file(e.path())?;
            }
        }
    }
    Ok(())
}

/// Print the difference between two layers. Returns whether there is any.
fn print_changes(a: &PkgDiff, b: &PkgDiff) -> bool {
    // Flatten both layers to "what does the system look like for the packages involved".
    let view = |d: &PkgDiff, o: &PkgDiff| {
        let mut v = std::collections::BTreeMap::new();
        for x in [d, o] {
            for (k, e) in &x.removed {
                v.insert(k.clone(), e.clone());
            }
            for (k, (e, _)) in &x.changed {
                v.insert(k.clone(), e.clone());
            }
        }
        for k in d.removed.keys() {
            v.remove(k);
        }
        for (k, (_, e)) in &d.changed {
            v.insert(k.clone(), e.clone());
        }
        v.extend(d.added.clone());
        v
    };
    let d = build::diff(&view(a, b), &view(b, a));
    for (title, items) in [
        ("Added", d.added.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>()),
        ("Changed", d.changed.iter().map(|(k, (x, y))| format!("{k} {x} -> {y}")).collect()),
        ("Removed", d.removed.iter().map(|(k, v)| format!("{k} {v}")).collect()),
    ] {
        if !items.is_empty() {
            println!("{title}:");
            for i in items {
                println!("  {i}");
            }
        }
    }
    d != PkgDiff::default()
}

fn status(json: bool, verbose: bool) -> Result<()> {
    let st = State::load()?;
    let req = Request::load()?;
    let gens = generations()?;
    let merged = merged_generation()?.map(|m| m.id);
    if json {
        let v = serde_json::json!({
            "current": st.current, "merged": merged, "stale": deploy::is_stale(),
            "request": req, "generations": gens,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!(
        "State: {}",
        if deploy::is_stale() { "layer needs a rebuild for this base image" } else { "idle" }
    );
    if gens.is_empty() {
        println!("No layers. Use `rpm-sysext install PACKAGE`.");
        return Ok(());
    }
    println!("Generations:");
    for m in &gens {
        let cur = Some(m.id) == st.current;
        let live = merged == Some(m.id);
        let date = chrono::DateTime::from_timestamp(m.created, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let note = match (cur, live) {
            (true, false) => " (staged)",
            (_, true) => " (live)",
            _ => "",
        };
        println!("{} {}{note}  {date}", if cur { "●" } else { " " }, m.id);
        let row = |k: &str, v: Vec<String>| {
            if !v.is_empty() {
                println!("{k:>24}: {}", v.join(" "));
            }
        };
        row("Base", vec![format!("{} ({})", m.base_name, m.base_id)]);
        let active =
            |v: Vec<String>| v.into_iter().filter(|p| !m.inactive.contains(p)).collect::<Vec<_>>();
        row("LayeredPackages", active(m.request.packages.clone()));
        row("LocalPackages", active(m.request.local.values().cloned().collect()));
        row("InactiveRequests", m.inactive.clone());
        row(
            "RemovedBasePackages",
            m.packages.removed.iter().map(|(k, v)| format!("{k}-{v}")).collect(),
        );
        row(
            "ReplacedBasePackages",
            m.packages.changed.iter().map(|(k, (a, b))| format!("{k} {a} -> {b}")).collect(),
        );
        if verbose {
            row("Installed", m.packages.added.iter().map(|(k, v)| format!("{k}-{v}")).collect());
        }
    }
    Ok(())
}

fn db(cmd: DbCmd) -> Result<()> {
    let cur = || State::load()?.current.context("no current generation");
    match cmd {
        DbCmd::List { generation } => {
            let m = load_generation(generation.map_or_else(cur, Ok)?)?;
            for (k, v) in &m.packages.added {
                println!("{k} {v}");
            }
        }
        DbCmd::Diff { from, to } => {
            let to = to.map_or_else(cur, Ok)?;
            let from = match from {
                Some(f) => f,
                None => generations()?
                    .iter()
                    .map(|m| m.id)
                    .find(|i| *i < to)
                    .context("no older generation")?,
            };
            if !print_changes(&load_generation(from)?.packages, &load_generation(to)?.packages) {
                println!("No package changes between {from} and {to}.");
            }
        }
    }
    Ok(())
}
