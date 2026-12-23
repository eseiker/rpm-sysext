# rpm-sysext

rpm-ostree style package layering for bootc hosts, built from parts that are already there:
`dnf` resolves and installs, `systemd-sysext` merges the result.

    sudo rpm-sysext install pcsc-lite zsh
    rpm-sysext status

## Installing

Packages for Fedora and Enterprise Linux 10 are in the
[eseiker/rpm-sysext](https://copr.fedorainfracloud.org/coprs/eseiker/rpm-sysext/) COPR.

On a running host, get the program once, and then let it manage itself as part of the layer:

    sudo ./rpm-sysext self-install
    sudo rpm-sysext install --copr eseiker/rpm-sysext rpm-sysext

From then on `rpm-sysext upgrade` and image updates also update rpm-sysext.

If you build your own image, install the package there, and run `sudo rpm-sysext self-install`
once on each host. The copy in `/var/lib/rpm-sysext/bin`, which early boot uses, follows the
package.

## How it works

A build runs the real `dnf` in a private mount namespace, where `/usr`, `/etc` and `/opt` are
writable overlays on the booted image and `/var`, `/run` and `/tmp` are scratch. Scriptlets,
presets, file ownership, capabilities and the rpm database all behave as on a normal system.
What ends up in the overlay is the layer, which systemd merges over `/usr`: an EROFS image, or
a plain directory if the base image has no `mkfs.erofs`.

Scriptlets cannot reach the running system: it has its own pid namespace, `/run` is hidden,
and `/sys` and `/proc/sys` are read-only.

* **One layer, one transaction.** All requested packages are resolved together, from scratch,
  for every change. The result depends on the request and the base image, not on history.
* **The base image is fixed.** Newer versions of base packages are hidden from the solver. A
  package that would need them is not installed; use `override replace` or update the image.
* **Layers belong to a base image.** Early in boot, before extensions are merged, the rpm
  database of the image is hashed. A layer built for another image is not merged. If the
  image was rolled back, the latest layer built for it is used again, and brought up to date
  in the background if you changed packages in between.
* **Image updates bring their layer along.** When bootc has staged a new image, however that
  was started, a layer for it is built in the background, on top of the staged files. It is
  there from the first boot. `status` shows it as "for the next image".
* **/etc is a three-way merge.** Files you edited or deleted stay that way. Unmodified files
  disappear with their package. Users, groups and login shells are added and never removed.
* **/var is only added to**, never changed or cleaned.
* **Units** enabled by presets are started when the layer goes live and on every boot.

## Commands

| rpm-ostree | rpm-sysext |
|---|---|
| `install`, `uninstall` (`remove`) | same; changes are live at once, `--staged` waits for a reboot |
| `upgrade` | same, for the layer; `--check` only looks. `--bootc` runs `bootc upgrade` first and builds the layer for the new image |
| `override remove`, `replace`, `reset` | same |
| `rollback`, `reset`, `cleanup`, `status` | same; `rollback N` picks a generation |
| `apply-live` | same, after `--staged` |
| `db list`, `db diff` | same, between generations |
| `refresh-md` | same (`makecache`) |
| | `prepare` builds the layer for the staged image by hand |
| | `copr enable`, `disable`, `remove`, `list`; also `install --copr OWNER/PROJECT PKG` |
| `search` | same, plus `info`, `list`, `provides`, `repoquery`, `repolist` from dnf |

`install` takes what dnf takes: names, globs, `@groups`, file paths, `.rpm` files and URLs.
`--enablerepo`, `--disablerepo` and `--setopt` are remembered for later rebuilds.

## COPR

    sudo rpm-sysext install --copr OWNER/PROJECT PACKAGE

Works without dnf's `copr` plugin and writes the same repository files. On Enterprise Linux
the best matching build root is picked from what the project offers (on AlmaLinux Kitten:
`alma-kitten+epel`, `almalinux-kitten`, `centos-stream`, `epel`; on stable releases `rhel+epel`
before `epel`, which follows CentOS Stream since version 10). `copr enable PROJECT CHROOT`
overrides that.

## Limits

* If the system reboots into a new image before its layer is ready (`bootc upgrade --apply`,
  or the build failed), that boot starts without a layer, which is then built right away. Look
  for "for the next image" in `rpm-sysext status` before rebooting, or use `upgrade --bootc`.
* Kernels, initramfs content and SELinux policy modules are out of scope. Policy modules that
  packages bring along are not loaded.
* Packages that change existing files in `/etc` (other than users, groups and shells) do not
  get to do so; there is a note when that happens.
* Not together with `bootc usr-overlay`: the kernel stacks at most two overlayfs levels, and
  a composefs root already uses one.

## Requirements

dnf 4 or dnf 5, systemd 257 or later, util-linux, and `/var` on a file system
that supports overlayfs upper layers (ext4, btrfs, xfs with ftype=1).

## Status

New, and tested in virtual machines and containers more than on real hosts. CI runs
`tests/integration.sh` on AlmaLinux Kitten 10 (dnf 4) and Fedora 44 (dnf 5), on x86_64 and
aarch64. If a layer gets in the way, `rpm-sysext reset` goes back to the plain image.

The package database (`src/db.rs`) and the program that resolves dependencies (`src/solver.rs`)
are separate on purpose, so that zypper or apt-rpm can be added next to dnf, and dpkg or pacman
next to rpm.

## Building

    cargo build --release --target aarch64-unknown-linux-musl

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
