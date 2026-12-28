#!/usr/bin/env bash
# Installs an image to a disk, builds a layer for it from here, and boots it once.
#
#   sudo tests/offline.sh IMAGE ostree|composefs BINARY
#
# The kernel here should have no SELinux, like the one of an installer may.
set -euo pipefail

image=$1 backend=$2 binary=$(realpath "$3")
work=$(mktemp -d /var/tmp/sysext-offline.XXXX)
mnt=$work/mnt disk=$work/disk.raw loop=
cleanup() {
    umount "$mnt" 2>/dev/null || true
    [[ -z $loop ]] || losetup -d "$loop" || true
    rm -rf "$work"
}
trap cleanup EXIT
fail() {
    printf 'FAILED: %s\n' "$*" >&2
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        printf '%s' "$*" | tail -c 3500 | sed 's/%/%25/g' | awk '{printf "%s%%0A", $0}' | sed 's/^/::error title=offline::/'
        echo
    fi
    exit 1
}

args=(--filesystem ext4 --via-loopback --wipe --karg console=ttyS0)
if [[ $backend == composefs ]]; then
    podman build -t localhost/sysext-test - <<EOF
FROM $image
RUN dnf -y install systemd-boot-unsigned && dnf clean all
EOF
    image=localhost/sysext-test args+=(--composefs-backend --bootloader systemd)
fi
truncate -s 10G "$disk"
podman run --rm --privileged --pid=host -v /var/lib/containers:/var/lib/containers -v /dev:/dev -v "$work:/out" \
    "$image" bootc install to-disk "${args[@]}" /out/disk.raw

loop=$(losetup -fP --show "$disk")
mkdir "$mnt"
mount "$(lsblk -bnro PATH,SIZE,TYPE "$loop" | awk '$3 == "part"' | sort -nk2 | tail -n 1 | cut -d' ' -f1)" "$mnt"
for etc in "$mnt"/ostree/deploy/*/deploy/*/etc "$mnt"/state/deploy/*/etc; do [[ ! -d $etc ]] || break; done
[[ -d $etc ]] || fail 'no /etc in the installed system'
[[ ! -e /sys/fs/selinux/enforce ]] || echo 'note: this kernel has SELinux'

cat >"$work/platform.toml" <<'EOF'
[[set]]
packages = ["words"]
optional = ["no-such-package"]
EOF
"$binary" offline "$mnt" --platform "$work/platform.toml" zsh pcsc-lite || fail 'rpm-sysext offline'
ls -l "$etc/resolv.conf" || true

# A file from here needs its label by hand.
put() {
    mkdir -p "$(dirname "$etc/$1")"
    cat >"$etc/$1"
    setfattr -n security.selinux -v "system_u:object_r:$2:s0" "$etc/$1"
}
# What a boot loader would have in /run.
put sysext-packages.d/10-other-name.toml etc_t <"$work/platform.toml"
setfattr -n security.selinux -v system_u:object_r:etc_t:s0 "$etc/sysext-packages.d"
put sysext-check.sh etc_t <<'EOF'
set -x
check() { "$@" || { echo "SYSEXT-CHECK failed: $*"; bad=1; }; }
none() { [ -z "$1" ]; }
check test "$(getenforce)" = Enforcing
check zsh -c true
check rpm -q zsh pcsc-lite words
check systemctl is-active pcscd.socket
check test ! -e /run/rpm-sysext/stale
check none "$(systemctl show -P ExecMainStartTimestamp rpm-sysext-rebuild)"
check rpm-sysext status
check none "$(grep -h /lib/rpm-sysext/ /sys/class/block/loop*/loop/backing_file)"
check none "$(grep /run/rpm-sysext/mounts /proc/self/mountinfo)"
check test "$(stat -c %C /usr/bin/zsh)" = system_u:object_r:shell_exec_t:s0
check test "$(stat -c %C /var/lib)" = system_u:object_r:var_lib_t:s0
check none "$(restorecon -Rnv /etc /var/lib/rpm-sysext/generations/*/manifest.json)"
check none "$(journalctl -b | grep -i 'avc: *denied' | grep -v permissive=1)"
[ -n "$bad" ] || echo 'SYSEXT-CHECK all good'
systemctl --no-block poweroff
EOF
put systemd/system/sysext-check.service systemd_unit_file_t <<'EOF'
[Unit]
After=multi-user.target
[Service]
Type=oneshot
ExecStart=/usr/bin/bash /etc/sysext-check.sh
StandardOutput=journal+console
StandardError=journal+console
EOF
mkdir -p "$etc/systemd/system/multi-user.target.wants"
ln -s ../sysext-check.service "$etc/systemd/system/multi-user.target.wants/"
setfattr -h -n security.selinux -v system_u:object_r:systemd_unit_file_t:s0 \
    "$etc/systemd/system/multi-user.target.wants/sysext-check.service"
umount "$mnt"
losetup -d "$loop"
loop=

timeout 600 qemu-system-x86_64 -enable-kvm -cpu host -m 3G -smp 2 -nographic -no-reboot -nic none \
    -bios /usr/share/ovmf/OVMF.fd -drive "file=$disk,format=raw,if=virtio" </dev/null 2>&1 | tee "$work/log" || true
grep -a 'SYSEXT-CHECK all good' "$work/log" >/dev/null ||
    fail "$(grep -a 'SYSEXT-CHECK' "$work/log" || tail -n 40 "$work/log")"
printf '\nAll good.\n'
