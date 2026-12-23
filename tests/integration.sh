#!/usr/bin/env bash
# Runs rpm-sysext in a bootc image with systemd as init and a read-only /usr.
#
#   sudo tests/integration.sh IMAGE BINARY
#
# The container's root is an overlay, so /usr has the same stacking depth as on a composefs
# host. SELinux and image updates through bootc are not covered here.
set -euo pipefail

image=$1 binary=$(realpath "$2") name=rpm-sysext-test-$$
engine=${ENGINE:-podman}

cleanup() { $engine rm -fv "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

$engine run -d --name "$name" --privileged --volume /var --volume "$binary:/run-me:ro" \
    ${ENGINE_ARGS:-} --entrypoint /bin/sh "$image" -c \
    'for u in NetworkManager systemd-resolved firewalld; do ln -sf /dev/null /etc/systemd/system/$u.service; done
     dns=$(cat /etc/resolv.conf); if [ -L /etc/resolv.conf ]; then rm /etc/resolv.conf; echo "$dns" >/etc/resolv.conf; fi
     mount --make-rshared / && mount --bind /usr /usr && mount -o remount,ro,bind /usr &&
     exec /sbin/init' >/dev/null

box() { $engine exec "$name" "$@"; }
step() { printf '\n=== %s\n' "$*"; }
fail() {
    local log
    log=$(box journalctl -b --no-pager -n 40 2>&1 || $engine logs --tail 40 "$name" 2>&1 || true)
    printf 'FAILED: %s\n%s\n' "$*" "$log" >&2
    if [[ -n ${GITHUB_ACTIONS:-} ]]; then
        # Readable on the pull request without opening the log.
        printf '%s\n\n%s' "$*" "$log" | tail -c 3500 | sed 's/%/%25/g' | awk '{printf "%s%%0A", $0}' |
            sed 's/^/::error title=integration::/'
        echo
    fi
    exit 1
}
# The reason for a failure is in the output, so only show it then.
rs() {
    local out
    printf '$ rpm-sysext %s\n' "$*"
    out=$(box rpm-sysext "$@" 2>&1) || { printf '%s\n' "$out"; fail "rpm-sysext $*: $(tail -n 25 <<<"$out")"; }
}
refused() {
    printf '$ rpm-sysext %s (must fail)\n' "$*"
    if box rpm-sysext "$@" >/dev/null 2>&1; then fail "rpm-sysext $* should have failed"; fi
}
ok() { box sh -c "$1" >/dev/null 2>&1 || fail "$1"; }
no() { if box sh -c "$1" >/dev/null 2>&1; then fail "should not hold: $1"; fi; }
etc() { box find /etc -xdev ! -path '/etc/systemd/system*' ! -name ld.so.cache -printf '%p %y %m %u:%g %s\n' | sort; }

state=
for _ in $(seq 60); do
    state=$(box systemctl is-system-running 2>/dev/null || true)
    case $state in running | degraded) break ;; esac
    sleep 1
done
[[ -n ${state:-} ]] || fail 'systemd did not start in the container'
box sh -c '. /etc/os-release; echo "$PRETTY_NAME, $(uname -m), $(getconf PAGESIZE) byte pages"'
no 'touch /usr/x'
ok 'curl -sS -o /dev/null https://mirrors.fedoraproject.org/' # the container has a network

step 'install'
out=$(box /run-me self-install 2>&1) || fail "self-install: $out"
before=$(etc)
rs install -y --dry-run zsh
no 'command -v zsh'
rs install -y zsh pcsc-lite
ok 'zsh -c true'
ok 'rpm -q zsh pcsc-lite'
ok 'systemctl is-active pcscd.socket'
ok 'getent passwd root && test "$(stat -c %U /usr/bin/zsh)" = root'
refused install -y no-such-package
refused uninstall -y bash
ok 'zsh -c true'

step 'units survive a swap of the layer'
rs install -y tmux httpd
ok 'systemctl is-active pcscd.socket'
ok 'getent passwd apache && test -d /var/www/html'
no 'systemctl is-active httpd'

step 'edited and deleted configuration is respected'
ok 'echo "# mine" >> /etc/httpd/conf.d/welcome.conf && rm /etc/httpd/conf.d/userdir.conf'
rs rebuild -y
ok 'grep -q mine /etc/httpd/conf.d/welcome.conf'
no 'test -e /etc/httpd/conf.d/userdir.conf'

step 'override and rollback'
rs override remove -y nano
no 'test -e /usr/bin/nano || rpm -q nano'
rs rollback
ok 'test -x /usr/bin/nano && rpm -q nano'
refused rollback 999

step 'staged'
rs uninstall -y --staged tmux
ok 'tmux -V'
rs apply-live
no 'command -v tmux'

step 'a layer for another image is neither used nor lost'
ok 'sed -i "s/\"base_id\": \"[0-9a-f]*\"/\"base_id\": \"0000000000000000\"/" /var/lib/rpm-sysext/generations/*/manifest.json'
ok 'systemctl stop systemd-sysext && systemctl restart rpm-sysext-select && systemctl start systemd-sysext'
no 'command -v zsh'
ok 'systemctl start rpm-sysext-rebuild'
ok 'zsh -c true && systemctl is-active pcscd.socket'

step 'the layer for the next image is built ahead'
# Another image: the same files with one package less in the database.
ok 'mkdir /var/next && unshare -m sh -c "umount -l /usr && cp -a /usr /var/next/"'
ok 'rpm --dbpath "/var/next$(realpath "$(rpm -E %_dbpath)")" -e --justdb --nodeps --noscripts --notriggers nano'
rs install -y words
old=$(box cat /etc/rpm-sysext/generation)
rs prepare --root /var/next
ok 'rpm -q nano && zsh -c true && systemctl is-active pcscd.socket'
ok 'rpm-sysext status | grep "for the next image"'
[[ $(box cat /etc/rpm-sysext/generation) == "$old" ]] || fail 'prepare changed the running system'
boot() {
    ok 'systemctl stop systemd-sysext pcscd.socket pcscd.service'
    ok "$1"
    ok 'systemctl restart rpm-sysext-select && systemctl start systemd-sysext && systemctl restart rpm-sysext-units'
    no 'test -e /run/rpm-sysext/stale'
    ok 'zsh -c true && test -e /usr/share/dict/words'
    ok 'for i in 1 2 3 4 5; do systemctl is-active pcscd.socket && exit; sleep 1; done; exit 1'
}
boot 'mount --bind /var/next/usr /usr && mount -o remount,ro,bind /usr'
no 'rpm -q nano'
[[ $(box cat /etc/rpm-sysext/generation) != "$old" ]] || fail 'the prepared layer was not used'
boot 'umount /usr'
ok 'rpm -q nano'
[[ $(box cat /etc/rpm-sysext/generation) == "$old" ]] || fail 'the old layer was not used again'
# Back on the other image after a change: its old layer is used until a new one is built.
boot 'mount --bind /var/next/usr /usr && mount -o remount,ro,bind /usr'
rs uninstall -y words
no 'test -e /usr/share/dict/words'
ok 'systemctl stop systemd-sysext && umount /usr'
ok 'systemctl restart rpm-sysext-select && systemctl start systemd-sysext'
ok 'zsh -c true && test -e /usr/share/dict/words && test -e /run/rpm-sysext/stale'
ok 'systemctl restart rpm-sysext-units'
ok 'for i in $(seq 120); do test -e /run/rpm-sysext/stale || exit 0; sleep 1; done; exit 1'
ok 'zsh -c true && ! test -e /usr/share/dict/words'
ok 'rm -rf /var/next'

step 'copr'
refused copr enable -y no-such-owner/no-such-project
rs install -y --copr "${COPR:-atim/lazygit}" "${COPR_PACKAGE:-lazygit}"
ok "command -v ${COPR_PACKAGE:-lazygit}"
rs uninstall -y "${COPR_PACKAGE:-lazygit}"
rs copr remove "${COPR:-atim/lazygit}"

step 'reset leaves /etc as it was'
rs reset -y
no 'command -v zsh || test -e /usr/sbin/httpd'
# Accounts and shells stay on purpose, and so does the file edited above.
left=$(diff <(echo "$before") <(etc) | grep '^[<>]' |
    grep -vE '/etc/(passwd|group|g?shadow|sub[ug]id|shells)-? ' | grep -vE '/etc/httpd(/conf\.d(/welcome\.conf)?)? ' || true)
[[ -z $left ]] || fail "left in /etc: $left"

step 'self-uninstall'
rs self-uninstall -y
ok 'test ! -e /var/lib/rpm-sysext && ! ls /etc/systemd/system | grep rpm-sysext'
printf '\nAll good.\n'
