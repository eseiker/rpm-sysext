# rpm-sysext, dpkg-sysext, pacman-sysext

rpm-ostree style package layering for bootc hosts, built from parts that are already there:
the distribution's package manager resolves and installs, `systemd-sysext` merges the result.

    sudo rpm-sysext install pcsc-lite zsh
    rpm-sysext status

It is one program, which goes by the package database of the system it runs on:

| Name | Packages from | Tested with |
|---|---|---|
| `rpm-sysext` | dnf 5 or dnf 4 | Fedora 44, AlmaLinux Kitten 10 |
| `dpkg-sysext` | apt | Debian 13 ([DaemonCores](https://github.com/daemoncores/debian-bootc)) |
| `pacman-sysext` | pacman | Arch Linux ([bootcrew](https://github.com/bootcrew/arch-bootc)) |

What follows says `rpm-sysext`, `dnf` and `rpm`; see [Debian](#debian) and
[Arch Linux](#arch-linux) for what is different there.

## Installing

Packages for Fedora and Enterprise Linux 10 are in the
[eseiker/rpm-sysext](https://copr.fedorainfracloud.org/coprs/eseiker/rpm-sysext/) COPR.

On a running host, get the program once, and then let it manage itself as part of the layer:

    sudo ./rpm-sysext self-install
    sudo rpm-sysext install --copr eseiker/rpm-sysext rpm-sysext

From then on `rpm-sysext upgrade` and image updates also update rpm-sysext.

There are no packages for Debian and Arch Linux yet. `self-install` sets the program up under
the right name; to update it, run `self-install` of a newer one.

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
  there from the first boot. `status` shows it as "for the next image". If the system restarts
  before it is done, shutting down takes until then, for ten minutes at most. If it cannot be
  built, for example without a network, it is built after the restart. The login screen starts
  again then if the layer has other versions of base packages and nobody has logged in.
* **/etc is a three-way merge.** Files you edited or deleted stay that way. Unmodified files
  disappear with their package. Users, groups and login shells are added and never removed.
* **/var is only added to**, never changed or cleaned.
* **Units** enabled by presets are started when the layer goes live and on every boot.

## Commands

| rpm-ostree | rpm-sysext |
|---|---|
| `install`, `uninstall` (`remove`) | same; changes are live at once, `--staged` waits for a reboot |
| `upgrade` | same, for the layer; `--check` only looks. `--bootc` runs `bootc upgrade` first; the new image is only used once its layer is built |
| `override remove`, `replace`, `reset` | same |
| `rollback`, `reset`, `cleanup`, `status` | same; `rollback N` picks a generation, `status --all` lists them |
| `apply-live` | same, after `--staged` |
| `usroverlay` | same: `/usr` is writable until the next boot, or `usroverlay --end` |
| `db list`, `db diff` | same, between generations |
| `refresh-md` | same (`makecache`) |
| | `prepare` builds the layer for the staged image, or a changed platform, by hand |
| | `copr enable`, `disable`, `remove`, `list`; also `install --copr OWNER/PROJECT PKG` |
| `search` | same, plus `info`, `list`, `provides`, `repoquery`, `repolist` from dnf |

`install` takes what dnf takes: names, globs, `@groups`, file paths, `.rpm` files and URLs.
`--enablerepo`, `--disablerepo` and `--setopt` are remembered for later rebuilds. So is
`--option=OPTION`, which passes on any option of the package manager.

On a terminal, a line says what is being done, and the output of the package manager only follows
when it fails. `--verbose` shows all of it, and so does the journal for what runs in the background.

## Packages for a platform

What the hardware needs is best not left to a list that people edit. Files named `NAME.toml` in
`sysext-packages.d` below `/usr/lib`, `/run` or `/etc` add packages to every layer, for example
from a boot loader that starts stock images on its own kernel. As with systemd, the file in
`/etc` wins over one with the same name in `/run`, that one over `/usr/lib`, and a link to
`/dev/null` turns it off.

    [[set]]
    when = { arch = "aarch64", family = "el", version = "10" }
    repos = ["epel"]
    packages = ["speakersafetyd"]
    optional = ["asahi-battery", "tiny-dfr"]
    enable = ["speakersafetyd.service"]

    [[set]]
    when = { arch = "aarch64", family = "el", version = "10", installed = ["mesa-dri-drivers"] }
    repos = ["copr"]
    replace = ["mesa-*"]
    expect = ["/usr/lib64/dri/asahi_dri.so"]

    [repo.epel]
    metalink = "https://mirrors.fedoraproject.org/metalink?repo=epel-$releasever&arch=$basearch"

    [repo.copr]
    baseurl = "https://example.com/epel-10-$basearch/"
    gpgkey = "https://example.com/pubkey.gpg"
    priority = 50

* Every set that fits the image is used. `family` is `el`, `fedora`, `debian`, `arch`, or the `ID`
  in os-release; `version` 10 also fits 10.3; `installed` lists packages the image has to have.
* A set is **one unit**: if its `packages` do not install, it is left out, and `status` says so.
  Every new build tries again. Of the `optional` ones, only those that fail are left out. What
  the image already has stays as it is; use `replace` for another version.
* `replace` takes these packages of the image from the repositories instead: from the ones that
  dnf prefers (`priority`), even if they are older.
* `record` is for what the platform has put in place by itself, such as the kernel that runs: RPM
  files next to this one, of which the headers are enough. In a layer's package database they are
  installed, and the packages that `unrecord` names are not, whose files stay. So what depends on
  the kernel gets the right one, for example the `-devel` package that DKMS needs. A record alone
  takes no layer.
* `next`, above the sets, is the path of the file that is going to be in the place of this one at
  the next start, when an update of the platform has put it there. `prepare` uses it, also if no
  image is staged.
* `enable` is for units without a preset. `expect` names files that should be there in the end;
  `status` shows the ones that are not.
* `repo` tables are what dnf has in `yum.repos.d`. These repositories are used for the sets that
  name them and for what people ask for, so that it fits, but only while a layer is built. To keep
  one from offering more, there is `includepkgs`. One with the same ID in `/etc/yum.repos.d` is used
  instead.
  For Debian they have the fields of a `.sources` file, and `Priority` for a pin, which is what
  takes packages from backports.

Everything goes into one transaction, together with what people asked for. If that does not work,
there is one for each set, which shows what to leave out. If the packages that people asked for stop
the build, there is still a layer with the ones for the platform, and the rest is tried again.
`override remove` also works on these packages.
`repo` does not work on Arch Linux.

## For installers

    rpm-sysext offline /mnt --platform sysext-packages.toml zsh

sets up a system that bootc has just installed, before it runs for the first time, and builds the
layer for it. `/mnt` is the file system that bootc installed to, with ostree or composefs.
`--platform` takes a file as in `sysext-packages.d`; the system needs one with the same content
when it boots, whatever its name. Packages to request can follow.

The package manager and everything else comes from the new system. The one here only needs
overlayfs, EROFS, loop devices, a network, and extended attributes of the target's file system
(ext4: `CONFIG_EXT4_FS_SECURITY`). SELinux labels are set even if this kernel has no SELinux. If a
layer cannot be built, the command fails, and the system tries again after booting.

## COPR

    sudo rpm-sysext install --copr OWNER/PROJECT PACKAGE

Works without dnf's `copr` plugin and writes the same repository files. On Enterprise Linux
the best matching build root is picked from what the project offers (on AlmaLinux Kitten:
`alma-kitten+epel`, `almalinux-kitten`, `centos-stream`, `epel`; on stable releases `rhel+epel`
before `epel`, which follows CentOS Stream since version 10). `copr enable PROJECT CHROOT`
overrides that.

## Debian

dpkg keeps its database in `/var/lib/dpkg`, but bootc does not touch `/var` when it updates the
image, so after an update that one describes the image that was installed first. Layers are
built on the database that is in the current image, and bring their own in
`/usr/lib/sysimage/dpkg`. While there is a layer, `/var/lib/dpkg` is a link to it; the directory
from before waits in `/var/lib/dpkg.before-sysext` and returns with `reset`.

An image that deletes `/var/lib/dpkg` without moving it to `/usr/lib/sysimage/dpkg` (as
bootcrew's Debian image does) cannot have layers: nothing knows which packages it has.

Requests are what `apt-get install` takes, including `name=version` and `name/release`. Units
that packages enable are started, like on any Debian. AppArmor profiles of new packages are
loaded at the next boot.

## Arch Linux

Installing today's packages on last week's image is a partial upgrade, which Arch does not
support for good reasons. So the packages come from the time when the image was made: from the
sync databases that the image has, or else from that day in the
[Arch Linux Archive](https://archive.archlinux.org/), which also has the package files that the
mirrors have deleted since. `upgrade` therefore finds nothing new until `bootc upgrade` brings
a new image, and then the layer moves along with it. Repositories other than `core`, `extra` and
`multilib` have no archive and are used as they are.

The pacman database has to be below `/usr` (`DBPath` in `pacman.conf`), as in bootcrew's images.
pacman cannot remove and install in one transaction, so `override remove` is one of its own.

## Limits

* If the system reboots into a new image before its layer is ready (`bootc upgrade --apply`,
  or the build failed), that boot starts without a layer, which is then built right away. Look
  for "for the next image" in `rpm-sysext status` before rebooting, or use `upgrade --bootc`.
* Kernels, initramfs content and SELinux policy modules are out of scope. Policy modules that
  packages bring along are not loaded.
* Packages that change existing files in `/etc` (other than users, groups and shells) do not
  get to do so; there is a note when that happens.
* Not together with `bootc usr-overlay`: the kernel stacks at most two overlayfs levels, and
  a composefs root already uses one. `rpm-sysext usroverlay` does the same without another level.

## Requirements

A package manager from the table above, systemd 257 or later, util-linux, and `/var` on a file system
that supports overlayfs upper layers (ext4, btrfs, xfs with ftype=1).

## Status

New, and tested in virtual machines and containers more than on real hosts. CI runs
`tests/integration.sh` on AlmaLinux Kitten 10 (dnf 4) and Fedora 44 (dnf 5), on x86_64 and
aarch64, and the shorter `tests/backends.sh` on Debian 13 (x86_64 and aarch64) and Arch Linux
(x86_64). `tests/offline.sh` installs Fedora (ostree and composefs) and Kitten to a disk and boots
them with SELinux in QEMU. dpkg and pacman are the newest part. If a layer gets in the way, `rpm-sysext reset` goes back to the plain image.

The package database (`src/db`) and the program that resolves dependencies (`src/solver`) are
separate on purpose, so that zypper or apt-rpm can be added next to dnf.

## Building

    cargo build --release --target aarch64-unknown-linux-musl

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in this project by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
