mod build;
mod copr;
mod db;
mod deploy;
mod etc;
mod next;
mod offline;
mod platform;
mod sandbox;
mod solver;
mod state;
mod util;

use anyhow::{bail, Context, Result};
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};
use next::NextImage;
use state::*;
use std::fs;
use std::io::IsTerminal;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use util::*;

/// Layer packages on bootc hosts, rpm-ostree style, using the distribution's package manager and
/// systemd-sysext.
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
    /// Show everything that the package manager says
    #[arg(short, long)]
    verbose: bool,
}

impl Tx {
    fn set_verbose(&self) {
        if self.verbose {
            std::env::set_var(VERBOSE, "1");
        }
    }
}

#[derive(Args, Clone, Default)]
struct DnfOpts {
    /// Enable a repository (dnf; remembered for rebuilds)
    #[arg(long, value_name = "REPO")]
    enablerepo: Vec<String>,
    /// Disable a repository (dnf; remembered for rebuilds)
    #[arg(long, value_name = "REPO")]
    disablerepo: Vec<String>,
    /// Set a dnf option (remembered for rebuilds)
    #[arg(long, value_name = "KEY=VALUE")]
    setopt: Vec<String>,
    /// Pass an option to the package manager, whichever it is (remembered for rebuilds)
    #[arg(long, value_name = "OPTION", allow_hyphen_values = true)]
    option: Vec<String>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the layer in use, the one for the next boot and the one to roll back to
    Status {
        /// Show all generations that are kept
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        /// Also list dependencies, and requests that the base image satisfies
        #[arg(short, long)]
        verbose: bool,
    },
    /// Add packages: whatever the package manager takes, or package files and URLs of them
    #[command(visible_alias = "in")]
    Install {
        #[arg(required = true)]
        packages: Vec<String>,
        /// Remove these requested packages in the same transaction
        #[arg(long, value_name = "PKG")]
        uninstall: Vec<String>,
        /// Enable this COPR project first (dnf)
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
        /// Run `bootc upgrade` first. A new image is only used once its layer is built
        #[arg(long)]
        bootc: bool,
        #[command(flatten)]
        tx: Tx,
    },
    /// Build the layer for the image that boots next (done by itself after `bootc upgrade`)
    Prepare {
        /// Use the image unpacked in this directory instead of the staged one
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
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
    /// Make /usr writable on top of the layer until the next boot, to try something
    #[command(visible_alias = "usr-overlay")]
    Usroverlay {
        /// Drop what was changed, now
        #[arg(long)]
        end: bool,
    },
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
    /// Manage COPR repositories (dnf)
    Copr {
        #[command(subcommand)]
        cmd: CoprCmd,
    },
    /// Download current repository metadata
    #[command(visible_alias = "makecache")]
    RefreshMd,
    /// Search packages
    #[command(disable_help_flag = true)]
    Search(Pass),
    /// Show package details
    #[command(disable_help_flag = true)]
    Info(Pass),
    /// List packages
    #[command(disable_help_flag = true, visible_alias = "ls")]
    List(Pass),
    /// Find what provides a file or capability (not with apt)
    #[command(disable_help_flag = true, visible_alias = "whatprovides")]
    Provides(Pass),
    /// Query repositories (dnf)
    #[command(disable_help_flag = true)]
    Repoquery(Pass),
    /// List repositories (not with apt)
    #[command(disable_help_flag = true)]
    Repolist(Pass),
    /// Set up boot integration and put this binary on PATH
    SelfInstall,
    /// Remove every layer and all traces of this tool
    SelfUninstall {
        #[arg(short = 'y', long)]
        assumeyes: bool,
    },
    /// Set up a system that bootc has just installed, from outside, with a layer for its first boot
    Offline {
        /// Where its file system is mounted
        root: PathBuf,
        /// A file as in /run/sysext-packages.d, for a platform that has it there after booting
        #[arg(long, value_name = "FILE")]
        platform: Vec<PathBuf>,
        packages: Vec<String>,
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
    /// Replace base packages with the repository version, or with package files or URLs of them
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
    // Rust ignores SIGPIPE, which makes `status | head` a panic.
    use nix::sys::signal::{signal, SigHandler, Signal};
    // SAFETY: the default action runs none of our code.
    let _ = unsafe { signal(Signal::SIGPIPE, SigHandler::SigDfl) };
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

fn passthrough(verb: &'static str, p: Pass) -> Result<()> {
    let solver = solver::host()?;
    let Some(cmd) = solver.query(verb) else { bail!("{} has no `{verb}`", solver.program()) };
    Err(Command::new(cmd[0]).args(&cmd[1..]).args(p.args).exec().into())
}

fn need_dnf() -> Result<()> {
    if tool() != "rpm-sysext" {
        bail!("this is only for systems with dnf");
    }
    Ok(())
}

fn real_main() -> Result<()> {
    // The same program under the name that fits the system.
    let cli = Cli::command().name(tool()).bin_name(tool());
    match Cli::from_arg_matches(&cli.get_matches())?.cmd {
        Cmd::Status { all, json, verbose } => status(all, json, verbose),
        Cmd::Search(p) => passthrough("search", p),
        Cmd::Info(p) => passthrough("info", p),
        Cmd::List(p) => passthrough("list", p),
        Cmd::Provides(p) => passthrough("provides", p),
        Cmd::Repoquery(p) => passthrough("repoquery", p),
        Cmd::Repolist(p) => passthrough("repolist", p),
        Cmd::Db { cmd } => db(cmd),
        Cmd::Copr { cmd: CoprCmd::List } => need_dnf().and_then(|()| copr::list()),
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
            ("base", Some(next)) => deploy::print_base(next),
            ("boot-select", _) => deploy::boot_select(),
            ("boot-units", _) => deploy::boot_units(),
            ("take-over", _) => deploy::take_over(),
            ("label", Some(var)) => offline::label(var),
            ("rebuild-if-stale", _) => rebuild_if_stale(),
            ("finish", _) => finish(),
            _ => bail!("unknown internal command"),
        };
    }
    if let Cmd::Offline { root, platform, packages } = &cmd {
        return offline::main(root, platform, packages);
    }
    let _lock = lock()?;
    let mut r = Request::load()?;
    match cmd {
        Cmd::Install { packages, uninstall, copr, dnf, tx } => {
            if !copr.is_empty() {
                need_dnf()?;
            }
            for p in &copr {
                copr::enable(p, None, tx.assumeyes)?;
            }
            drop_requested(&mut r, &uninstall)?;
            add_options(&mut r, &dnf)?;
            add_requested(&mut r, &packages)?;
            transact(r, &tx, Mode::Change)
        }
        Cmd::Uninstall { packages, install, tx } => {
            drop_requested(&mut r, &packages)?;
            add_requested(&mut r, &install)?;
            transact(r, &tx, Mode::Change)
        }
        Cmd::Upgrade { check, bootc, tx } => {
            tx.set_verbose();
            if bootc && NextImage::upgrade(prepare)? {
                println!("Reboot to use the new image.");
                return Ok(());
            }
            let tx = if check { Tx { dry_run: true, ..tx } } else { tx };
            transact(r, &tx, if check { Mode::Check } else { Mode::Upgrade })
        }
        Cmd::Prepare { root: Some(p) } => prepare(NextImage::Tree(fs::canonicalize(p)?)),
        Cmd::Prepare { root: None } => prepare_staged(),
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
                    let spec = match import_file(&p)? {
                        Some((_, f)) => root("local").join(f).to_string_lossy().into_owned(),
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
            let platform = deploy::base(None)?.platform;
            if !platform.is_empty() {
                println!(
                    "At the next boot, the packages for this platform return. To do without them, \
                     link /etc/sysext-packages.d/{} to /dev/null.",
                    platform.files.join(" and ")
                );
            }
            Ok(())
        }
        Cmd::ApplyLive => deploy::switch(State::load()?.current, true),
        Cmd::Usroverlay { end } => deploy::usroverlay(end),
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
        Cmd::Copr { .. } if need_dnf().is_err() => need_dnf(),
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
            if !assumeyes && !confirm(&format!("Remove every layer and {} itself?", tool()))? {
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

fn add_options(r: &mut Request, d: &DnfOpts) -> Result<()> {
    if [&d.enablerepo, &d.disablerepo, &d.setopt].iter().any(|v| !v.is_empty()) {
        need_dnf()?;
    }
    for (flag, vals) in
        [("enablerepo", &d.enablerepo), ("disablerepo", &d.disablerepo), ("setopt", &d.setopt)]
    {
        for v in vals {
            push_unique(&mut r.solver_options, format!("--{flag}={v}"));
        }
    }
    for o in &d.option {
        if !o.starts_with('-') {
            bail!("`{o}` is not an option");
        }
        push_unique(&mut r.solver_options, o.clone());
    }
    Ok(())
}

/// Copy a local or remote package file into our store, so that rebuilds do not depend on the original.
fn import_file(spec: &str) -> Result<Option<(String, String)>> {
    let db = db::host()?;
    if !db.is_package_file(spec) {
        return Ok(None);
    }
    let dir = root("local");
    fs::create_dir_all(&dir)?;
    // With the original ending, which some package managers look at.
    let tmp = dir.join(format!(".incoming-{}", spec.rsplit('/').next().unwrap_or("package")));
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
        match import_file(s)? {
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
                "{s} is not layered (to hide a base package use `{} override remove {s}`)",
                tool()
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
    apply(&req, tx, mode)?;
    if tx.dry_run {
        return Ok(());
    }
    req.save()
}

/// `transact` without making this what people asked for.
fn apply(req: &Request, tx: &Tx, mode: Mode) -> Result<()> {
    tx.set_verbose();
    if !tx.staged && !tx.dry_run {
        deploy::check_live()?; // before building for minutes
    }
    let st = State::load()?;
    let current = st.current_manifest()?;
    if req.is_empty() && deploy::base(None)?.platform.is_empty() {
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
        println!("Back to the plain base image.");
        return Ok(());
    }

    let job = build::Job {
        request: req.clone(),
        previous: st.etc_manifest()?,
        refresh: matches!(mode, Mode::Upgrade | Mode::Check) && !tx.cache_only,
        cache_only: tx.cache_only,
        next: None,
    };
    let built = Built::new(&job)?;
    let m = &built.manifest;
    let current = current.as_ref();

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
            drop(built);
            std::process::exit(77);
        }
        // The request may still differ, e.g. a dependency that is now wanted explicitly.
        if !tx.dry_run && current.is_some_and(|c| c.request == *req && c.platform == m.platform) {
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

    let id = built.store()?;
    if let Err(e) = deploy::switch(Some(id), !tx.staged) {
        if State::load()?.current != Some(id) {
            let _ = fs::remove_dir_all(gen_dir(id));
        }
        return Err(e);
    }
    prune(2)?;
    if tx.staged {
        println!("Generation {id} will be used from the next boot (or `{} apply-live`).", tool());
    } else {
        println!("Generation {id} is live.");
    }
    prepare_again();
    Ok(())
}

/// The result of a build that has not been stored as a generation yet.
struct Built {
    manifest: Manifest,
    work: std::path::PathBuf,
}

impl Built {
    fn new(job: &build::Job) -> Result<Self> {
        let work = root("work");
        if work.exists() {
            fs::remove_dir_all(&work).context("clearing the work directory")?;
        }
        fs::create_dir_all(&work)?;
        let mut built = Built { manifest: Manifest::default(), work };
        write_json(&built.work.join("job.json"), job)?;
        let status =
            Command::new(deploy::SELF).args(["internal", "build"]).arg(&built.work).status()?;
        if !status.success() {
            bail!("the layer was not built; nothing changed");
        }
        built.manifest = read_json(&built.work.join("manifest.json"))?.context("no manifest")?;
        Ok(built)
    }

    fn store(mut self) -> Result<u64> {
        let mut st = State::load()?;
        let id = st.next_id.max(1);
        self.manifest.id = id;
        let g = gen_dir(id);
        if g.exists() {
            fs::remove_dir_all(&g)?;
        }
        fs::create_dir_all(&g)?;
        let layer = if self.work.join("layer.raw").exists() {
            ("layer.raw", format!("{}.raw", tool()))
        } else {
            ("image", tool().to_string())
        };
        for (from, to) in
            [layer, ("etc", "etc".into()), ("lines", "lines".into()), ("var.new", "var".into())]
        {
            fs::rename(self.work.join(from), g.join(&to))
                .with_context(|| format!("storing {to}"))?;
        }
        write_json(&g.join("manifest.json"), &self.manifest)?;
        st.next_id = id + 1;
        st.save()?;
        Ok(id)
    }
}

impl Drop for Built {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.work);
    }
}

/// Build the layer for an image that is not running yet, so that it is there on first boot.
fn prepare(next: NextImage) -> Result<()> {
    let request = Request::load()?;
    let base = deploy::base(Some(&next))?;
    if request.is_empty() && base.platform.is_empty() {
        println!("No packages are layered.");
        return Ok(());
    }
    let st = State::load()?;
    let for_image = |m: &Manifest| m.base_id == base.id && m.platform == base.platform;
    let mut failed = None;
    let id = match generations()?.into_iter().find(|m| for_image(m) && m.request == request) {
        Some(m) => {
            println!("Generation {} already fits the next start.", m.id);
            m.id
        }
        None => {
            let mut job = build::Job {
                request: request.clone(),
                previous: st.etc_manifest()?,
                refresh: true,
                cache_only: false,
                next: Some(next.clone()),
            };
            let mut build = |request: &Request| {
                job.request = request.clone();
                (job.refresh, job.cache_only) = (true, false);
                let built = Built::new(&job).or_else(|_| {
                    eprintln!("Trying again with cached metadata and packages.");
                    (job.refresh, job.cache_only) = (false, true);
                    Built::new(&job)
                })?;
                if built.manifest.base_id != base.id {
                    bail!("the staged image changed during the build");
                }
                built.store()
            };
            match build(&request) {
                Ok(id) => id,
                Err(e) if request.is_empty() || base.platform.is_empty() => return Err(e),
                Err(e) => {
                    failed = Some(e);
                    match generations()?.into_iter().find(for_image) {
                        Some(m) => m.id,
                        None => {
                            eprintln!("{PLATFORM_ONLY}");
                            build(&Request::default())?
                        }
                    }
                }
            }
        }
    };
    let mut st = State::load()?;
    st.prepared = Some(Prepared { image: next, id });
    st.save()?;
    prune(2)?;
    println!("Generation {id} is ready for the next start.");
    // It has not got everything, so this is not over.
    failed.map_or(Ok(()), Err)
}

/// What the next start has that this one does not: an image, other files for the platform, or both.
fn next_start() -> Result<Option<(NextImage, deploy::Base)>> {
    let next = match NextImage::staged()? {
        Some(n) => n,
        None if platform::will_change()? => NextImage::Booted,
        None => return Ok(None),
    };
    let base = deploy::base(Some(&next))?;
    Ok(Some((next, base)))
}

/// What has no layer because building one failed.
fn failed_flag() -> PathBuf {
    Path::new("/run").join(tool()).join("prepare-failed")
}

fn prepare_staged() -> Result<()> {
    let Some(mut next) = next_start()? else {
        println!("No new image is staged.");
        return Ok(());
    };
    loop {
        let done = prepare(next.0.clone());
        // Another one may have been staged meanwhile. systemd does not watch the path while the
        // service that it starts is running.
        match next_start()? {
            Some(n) if n != next => next = n,
            _ => {
                let flag = failed_flag();
                fs::create_dir_all(flag.parent().unwrap())?;
                match done {
                    Ok(()) if flag.exists() => fs::remove_file(flag)?,
                    Ok(()) => {}
                    Err(_) => write_json(&flag, &next)?,
                }
                return done;
            }
        }
    }
}

/// Runs when the system goes down, in case that comes before the layer for the next image is
/// ready. What failed before is not worth the wait.
fn finish() -> Result<()> {
    let state = Command::new("systemctl").arg("is-system-running").output()?;
    if state.stdout.trim_ascii() != b"stopping" || !changes_next()? {
        return Ok(());
    }
    let _lock = lock()?;
    if next_start()? == read_json(&failed_flag())? {
        println!("No layer for the next image, building it failed before.");
        return Ok(());
    }
    prepare_staged()
}

/// One package that does not install should not take down what the hardware needs.
const PLATFORM_ONLY: &str = "Building a layer with only the packages for this platform.";

fn changes_next() -> Result<bool> {
    Ok(next::is_staged() || platform::will_change()?)
}

/// After a change, the layer built ahead no longer has what was asked for.
fn prepare_again() {
    if changes_next().unwrap_or(false) {
        println!("The layer for the next start is updated in the background.");
        try_run(
            "systemctl",
            ["start".into(), "--no-block".into(), deploy::unit("prepare.service")],
        );
    }
}

fn rebuild_if_stale() -> Result<()> {
    if !deploy::is_stale() {
        return Ok(());
    }
    let _lock = lock()?;
    if !deploy::is_stale() {
        return Ok(());
    }
    let late = merged_generation()?.is_none();
    let done = rebuild();
    if late {
        deploy::renew_login_screen().unwrap_or_else(|e| eprintln!("warning: {e:#}"));
    }
    done
}

fn rebuild() -> Result<()> {
    let req = Request::load()?;
    let base = deploy::base(None)?;
    if req.is_empty() && base.platform.is_empty() {
        deploy::not_stale();
        return Ok(());
    }
    let for_image = |m: &Manifest| m.base_id == base.id && m.platform == base.platform;
    // Booted back into an image we already have a layer for?
    if let Some(m) = generations()?.iter().find(|m| for_image(m) && m.request == req) {
        return deploy::switch(Some(m.id), true);
    }
    // Packages and metadata are usually still cached, so this mostly works offline and early.
    let tx = Tx { assumeyes: true, cache_only: true, ..Default::default() };
    if let Err(e) = transact(req.clone(), &tx, Mode::Force) {
        eprintln!("rebuilding from the cache failed ({e:#}); waiting for the network");
        run(Command::new("systemctl").args(["start", "network-online.target"]))?;
        let tx = Tx { cache_only: false, ..tx };
        let platform_only = !req.is_empty() && !base.platform.is_empty();
        if let Err(e) = transact(req, &tx, Mode::Force) {
            if platform_only && !merged_generation()?.as_ref().is_some_and(for_image) {
                eprintln!("{PLATFORM_ONLY}");
                apply(&Request::default(), &tx, Mode::Force)?;
                deploy::still_stale()?;
            }
            // It has not got everything, so this is not over.
            return Err(e);
        }
    }
    Ok(())
}

fn rollback(to: Option<u64>, live: bool) -> Result<()> {
    let st = State::load()?;
    let base = deploy::base(None)?;
    let target = match to {
        Some(id) => load_generation(id)?,
        None => generations()?
            .into_iter()
            .find(|m| {
                m.base_id == base.id
                    && m.platform.records() == base.platform.records()
                    && st.current.is_none_or(|c| m.id < c)
            })
            .context("no older generation for this base image")?,
    };
    if target.base_id != base.id {
        bail!("generation {} was built for another base image", target.id);
    }
    if let Some(c) = st.current_manifest()? {
        print_changes(&c.packages, &target.packages);
    }
    deploy::switch(Some(target.id), live)?;
    target.request.save()?;
    println!("Generation {} is {}.", target.id, if live { "live" } else { "staged" });
    prepare_again();
    Ok(())
}

/// Keep the current generation plus `keep` older ones per base image, for the last few images.
fn prune(keep: usize) -> Result<()> {
    // bootc has at most a running, a staged and a rollback image (pinned ones aside).
    const IMAGES: usize = 3;
    let st = State::load()?;
    let gens = generations()?;
    let needed = [st.current, st.prepared.as_ref().map(|p| p.id)];
    let mut per_base: Vec<(&str, usize)> = Vec::new();
    for m in gens.iter().filter(|m| needed.contains(&Some(m.id))) {
        if !per_base.iter().any(|(b, _)| *b == m.base_id) {
            per_base.push((&m.base_id, 0));
        }
    }
    for m in gens.iter().filter(|m| !needed.contains(&Some(m.id))) {
        let known = per_base.iter().position(|(b, _)| *b == m.base_id);
        let i = known.unwrap_or_else(|| {
            per_base.push((&m.base_id, 0));
            per_base.len() - 1
        });
        per_base[i].1 += 1;
        if i >= IMAGES || per_base[i].1 > keep {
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

/// What `rpm-ostree status` has: what boots next, what is live, and what `rollback` goes back to.
fn relevant<'a>(gens: &'a [Manifest], st: &State, merged: Option<u64>) -> Vec<&'a Manifest> {
    let get = |id: Option<u64>| gens.iter().find(|m| Some(m.id) == id);
    let current = get(st.current);
    let back = gens.iter().find(|m| {
        current.is_none_or(|c| {
            m.base_id == c.base_id && m.platform.records() == c.platform.records() && m.id < c.id
        })
    });
    let mut out: Vec<&Manifest> = Vec::new();
    for m in [get(st.prepared.as_ref().map(|p| p.id)), current, get(merged), back] {
        out.extend(m.filter(|m| !out.iter().any(|o| o.id == m.id)));
    }
    out
}

/// One line for all packages with the same change.
fn grouped<'a>(pkgs: impl Iterator<Item = (&'a String, String)>) -> Vec<String> {
    let mut by_change = std::collections::BTreeMap::<String, Vec<&str>>::new();
    for (key, change) in pkgs {
        let name = key.rsplit_once('.').map_or(key.as_str(), |(name, _)| name);
        by_change.entry(change).or_default().push(name);
    }
    by_change.into_iter().map(|(change, names)| format!("{} {change}", names.join(" "))).collect()
}

fn status(all: bool, json: bool, verbose: bool) -> Result<()> {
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
        if deploy::is_stale() {
            "layer needs a rebuild for this base image"
        } else if deploy::is_preparing() {
            "building the layer for the next image"
        } else {
            "idle"
        }
    );
    let shown = if all { gens.iter().collect() } else { relevant(&gens, &st, merged) };
    if shown.is_empty() {
        println!("No layers. Use `{} install PACKAGE`.", tool());
        return Ok(());
    }
    println!("Generations:");
    for (i, m) in shown.into_iter().enumerate() {
        if i > 0 {
            println!();
        }
        let cur = Some(m.id) == st.current;
        let live = merged == Some(m.id);
        let date = chrono::DateTime::from_timestamp(m.created, 0)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let note = match (cur, live) {
            (true, false) => " (staged)",
            (_, true) => " (live)",
            _ if st.prepared.as_ref().is_some_and(|p| p.id == m.id) => " (for the next image)",
            _ => "",
        };
        println!("{} {}{note}  {date}", if live { "●" } else { " " }, m.id);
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
        if verbose {
            row("InactiveRequests", m.inactive.clone());
        }
        row("PlatformPackages", m.platform.sets.iter().map(platform::Set::name).collect());
        row("PlatformFiles", m.platform.files.clone());
        for n in &m.notes {
            row("Note", vec![n.clone()]);
        }
        if live && cur && m.request != req {
            row(
                "Note",
                vec!["not (all of) what was requested, see `journalctl -u '*-sysext-*'`".into()],
            );
        }
        let removed = grouped(m.packages.removed.iter().map(|(k, v)| (k, v.clone())));
        let replaced = m.packages.changed.iter().map(|(k, (a, b))| (k, format!("{a} -> {b}")));
        for (key, lines) in
            [("RemovedBasePackages", removed), ("ReplacedBasePackages", grouped(replaced))]
        {
            for (i, line) in lines.into_iter().enumerate() {
                println!(
                    "{:>24}{} {line}",
                    if i == 0 { key } else { "" },
                    if i == 0 { ":" } else { " " }
                );
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_shows_what_matters_now() {
        let gens: Vec<Manifest> = [(9, "b"), (8, "a"), (7, "a"), (6, "b"), (5, "a")]
            .map(|(id, base)| Manifest { id, base_id: base.into(), ..Default::default() })
            .into();
        let ids = |current, merged| {
            let st = State { current, ..Default::default() };
            relevant(&gens, &st, merged).iter().map(|m| m.id).collect::<Vec<_>>()
        };
        assert_eq!(ids(Some(8), Some(8)), [8, 7]);
        assert_eq!(ids(Some(8), Some(7)), [8, 7]);
        assert_eq!(ids(Some(5), Some(8)), [5, 8]); // `rollback 5 --staged`
        assert_eq!(ids(Some(9), Some(9)), [9, 6]);
        assert_eq!(ids(None, None), [9]);
    }

    #[test]
    fn same_changes_are_one_line() {
        let pkgs = ["a.x86_64", "b.noarch", "c.d.x86_64"].map(String::from);
        let lines = grouped(pkgs.iter().zip(["1 -> 2", "1 -> 3", "1 -> 2"].map(String::from)));
        assert_eq!(lines, ["a c.d 1 -> 2", "b 1 -> 3"]);
    }
}
