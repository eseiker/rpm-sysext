#!/usr/bin/env bash
# What tests/integration.sh does for rpm, in short for the other package managers.
#
#   sudo tests/backends.sh pacman|dpkg IMAGE BINARY
set -euo pipefail

kind=$1 image=$2 binary=$3 tool=$1-sysext
# shellcheck source=tests/lib.sh
. "$(dirname "$0")/lib.sh"

case $kind in
pacman)
    pcsc=pcsclite base=dosfstools conf=/etc/nanorc with_conf=nano
    has() { ok "pacman -Q $1"; }
    lacks() { no "pacman -Q $1"; }
    ;;
dpkg)
    pcsc=pcscd base=nano conf=/etc/zsh/zlogin with_conf=zsh
    has() { ok "dpkg-query -W -f '\${db:Status-Abbrev}' $1 | grep '^ii'"; }
    lacks() { no "dpkg-query -W -f '\${db:Status-Abbrev}' $1 | grep '^ii'"; }
    ;;
esac

box sh -c '. /etc/os-release; echo "$PRETTY_NAME, $(uname -m), $(systemctl --version | head -n 1)"'
no 'touch /usr/x'

step 'install'
out=$(box /run-me self-install 2>&1) || fail "self-install: $out"
before=$(etc)
ok "$tool --help | grep 'Usage: $tool'"
rs install -y --dry-run zsh
no 'command -v zsh'
rs install -y zsh "$pcsc" "$with_conf"
ok 'zsh -c true'
has zsh
has "$pcsc"
has "$base"
# Debian enables what it installs, Arch leaves that to the user.
if [[ $kind == pacman ]]; then ok 'systemctl enable --now pcscd.socket'; fi
ok 'systemctl is-active pcscd.socket'
refused install -y no-such-package
refused install -y --copr a/b c

step 'swap, edited and deleted configuration'
rs install -y tmux
ok 'command -v tmux && ! ldd /usr/bin/tmux | grep "not found" && systemctl is-active pcscd.socket'
ok "echo '# mine' >>$conf"
rs rebuild -y
ok "grep mine $conf"
ok "rm $conf"
rs rebuild -y
no "test -e $conf"

step 'override and rollback'
rs override remove -y "$base"
lacks "$base"
has tmux
rs rollback
has "$base"

step 'staged'
rs uninstall -y --staged tmux
ok 'command -v tmux && ! ldd /usr/bin/tmux | grep "not found"'
rs apply-live
no 'command -v tmux'

step 'without a network'
rs rebuild -y -C
ok 'zsh -c true'

if [[ $kind == pacman ]]; then
    step 'packages that the mirrors no longer have'
    ok 'mv /etc/pacman.d/mirrorlist /root/ && echo "Server = https://geo.mirror.pkgbuild.com/gone/\$repo/os/\$arch" >/etc/pacman.d/mirrorlist'
    rs install -y tree
    has tree
    rs uninstall -y tree
    ok 'mv /root/mirrorlist /etc/pacman.d/'
fi

step 'kernel modules for a kernel that is not in the image'
case $kind in
pacman)
    # The hook for DKMS looks for this directory, which only the kernel itself brings.
    rs install -y linux-lts-headers
    ok 'cd /usr/lib/modules/*-lts && mkdir -p "/root/p$PWD/kernel" && touch "/root/p$PWD/kernel/none" && cd /root/p &&
        printf "pkgname = kernel-dir\npkgver = 1-1\narch = any\nsize = 0\n" >.PKGINFO &&
        tar --zstd -cf ../kernel-dir-1-1-any.pkg.tar.zst .PKGINFO usr'
    rs install -y /root/kernel-dir-1-1-any.pkg.tar.zst
    headers='linux-lts-headers kernel-dir'
    rs install -y v4l2loopback-dkms
    ;;
dpkg)
    headers=linux-headers-rt-$(box dpkg --print-architecture)
    rs install -y "$headers" v4l2loopback-dkms
    ;;
esac
built=$(box sh -c 'ls /usr/lib/modules/*/updates/dkms/v4l2loopback.ko*' 2>&1) ||
    fail "no module: $(grep -iE 'dkms|headers|error|kernel' <<<"$out" | tail -n 25)"
ok "modinfo -F vermagic $built | grep -F \"$(cut -d/ -f5 <<<"$built") \""
no "ls ${built%/updates/*}/initramfs.img"
# shellcheck disable=SC2086
rs uninstall -y $headers v4l2loopback-dkms
no "ls $built"

step 'packages for the platform'
ok 'mkdir -p /etc/sysext-packages.d'
box sh -c 'printf %s "$1" >/etc/sysext-packages.d/test.toml' sh '
[[set]]
packages = ["tree"]
optional = ["no-such-package"]

[[set]]
when = { family = "debian", version = "13" }
repos = ["backports"]
packages = ["libgl1-mesa-dri"]
replace = ["mesa-*", "lib*mesa*", "libgbm1"]

[repo.backports]
URIs = "http://deb.debian.org/debian"
Suites = "trixie-backports"
Components = "main"
Signed-By = "/usr/share/keyrings/debian-archive-keyring.gpg"
Priority = 990
'
rs rebuild -y
has tree
ok "$tool status | grep 'Note: without no-such-package'"
if [[ $kind == dpkg ]]; then
    [[ $(box dpkg-query -W -f '${Version}' libgl1-mesa-dri) == *bpo* ]] ||
        fail "Mesa is not from backports: $(grep -iE 'warning|error|^E: |backports|depends|without' <<<"$out")"
    ok 'ls /usr/lib/*/dri/asahi_dri.so && ! ls /etc/apt/sources.list.d /etc/apt/preferences.d | grep platform'
fi
# Without what cannot be installed, one transaction is enough.
ok "sed -i /no-such-package/d /etc/sysext-packages.d/test.toml"
if [[ $kind == pacman ]]; then ok "printf '[[set]]\npackages = [\"dos2unix\"]\n' >/etc/sysext-packages.d/more.toml"; fi
rs rebuild -y
has tree
[[ $(grep -cE ' newly installed, |^:: Processing package changes' <<<"$out") == 1 ]] || fail "not one transaction: $out"
if [[ $kind == dpkg ]]; then ok "dpkg-query -W -f '\${Version}' libgl1-mesa-dri | grep bpo"; fi
ok 'rm -r /etc/sysext-packages.d'
rs rebuild -y
lacks tree

step 'the layer for the next image is built ahead'
# Another image: the same files with one package less in the database.
ok 'mkdir /var/next && unshare -m sh -c "umount -l /usr && cp -a /usr /var/next/"'
case $kind in
pacman) ok "rm -r /var/next/usr/lib/sysimage/lib/pacman/local/$base-[0-9]*" ;;
dpkg)
    # The way ostree has the /var of an image.
    db=/var/next/usr/share/factory/var/lib/dpkg
    ok "mkdir -p ${db%/*} && cp -a /var/lib/dpkg.before-sysext $db &&
        awk -v RS= -v ORS='\n\n' '!/^Package: $base\n/' $db/status >/tmp/s && cp /tmp/s $db/status"
    ;;
esac
rs install -y tmux
old=$(box cat "/etc/$tool/generation")
rs prepare --root /var/next
has "$base"
[[ $(box cat "/etc/$tool/generation") == "$old" ]] || fail 'prepare changed the running system'
complete() {
    no "test -e /run/$tool/stale"
    ok 'zsh -c true && command -v tmux && systemctl is-active pcscd.socket'
    has tmux
}
boot /var/next
complete
lacks "$base"
[[ $(box cat "/etc/$tool/generation") != "$old" ]] || fail 'the prepared layer was not used'
boot
complete
has "$base"
[[ $(box cat "/etc/$tool/generation") == "$old" ]] || fail 'the old layer was not used again'
ok 'rm -rf /var/next'

step 'reset leaves /etc as it was'
rs reset -y
no 'command -v zsh'
has "$base"
lacks zsh
# The Debian image writes network/interfaces at every boot.
left=$(diff <(echo "$before") <(etc) | grep '^[<>]' |
    grep -vE '/etc/(passwd|group|g?shadow|sub[ug]id|shells|pacman.d/gnupg/.*|network/interfaces)-? ' || true)
[[ -z $left ]] || fail "left in /etc: $left"

step 'self-uninstall'
rs self-uninstall -y
ok "test ! -e /var/lib/$tool && ! ls /etc/systemd/system | grep $tool"
if [[ $kind == dpkg ]]; then ok 'test -d /var/lib/dpkg -a ! -L /var/lib/dpkg -a ! -e /var/lib/dpkg.before-sysext'; fi
printf '\nAll good.\n'
