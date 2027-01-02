#!/usr/bin/env bash
# Runs rpm-sysext in a bootc image with systemd as init and a read-only /usr.
#
#   sudo tests/integration.sh IMAGE BINARY RPM
#
# The container's root is an overlay, so /usr has the same stacking depth as on a composefs
# host. SELinux and image updates through bootc are not covered here.
set -euo pipefail

image=$1 binary=$2 tool=rpm-sysext
ENGINE_ARGS="${ENGINE_ARGS:-} --volume $(realpath "$3"):/rpm-sysext.rpm:ro --volume $(realpath "$(dirname "$3")")/repo:/platform-test:ro"
# shellcheck source=tests/lib.sh
. "$(dirname "$0")/lib.sh"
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

step 'short output on a terminal'
# What is left on the screen in the end.
on_terminal() { $engine exec -t "$name" rpm-sysext "$@" | sed 's/\r$//; s/.*\r//'; }
out=$(on_terminal rebuild -n) || fail "rebuild on a terminal: $out"
grep -q '^Installing zsh, pcsc-lite\.\.\. done' <<<"$out" || fail "no progress: $out"
! grep -q 'Complete!' <<<"$out" || fail "output of dnf: $out"
out=$(on_terminal rebuild -nv) || fail "rebuild -v on a terminal: $out"
grep -q 'Complete!' <<<"$out" || fail "no output of dnf: $out"
out=$(on_terminal install -n no-such-package) && fail 'installed no-such-package'
grep -qi 'no match' <<<"$out" || fail "no reason: $out"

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
ok 'rm /etc/httpd/conf.d/welcome.conf'
rs rebuild -y
no 'test -e /etc/httpd/conf.d/welcome.conf'

step 'override and rollback'
rs override remove -y nano
no 'test -e /usr/bin/nano || rpm -q nano'
ok 'zsh -c true && rpm -q zsh pcsc-lite tmux'
[[ $(grep -cx 'Running transaction' <<<"$out") == 1 ]] || fail "not one transaction: $out"
rs rollback
ok 'test -x /usr/bin/nano && rpm -q nano'
ok 'test "$(rpm-sysext status | grep -c Base:)" = 2 && test "$(rpm-sysext status --all | grep -c Base:)" -gt 2'
ok 'rpm-sysext status | grep "^● .*(live)"'
refused rollback 999
# Removed from the image, but requested for the layer or needed by something that is.
rs override remove -y nano --install nano
ok 'test -x /usr/bin/nano && rpm -q nano && zsh -c true'
rs override remove -y less --install git-core
ok 'rpm -q nano less git-core && less --version && git --version'
rs override reset -y --all
rs uninstall -y nano git-core
no 'command -v git'

step 'staged'
rs uninstall -y --staged tmux
ok 'tmux -V'
rs apply-live
no 'command -v tmux'

step 'a writable session'
rs usroverlay
ok 'touch /usr/x && zsh -c true && systemctl is-active pcscd.socket'
refused usroverlay
refused install -y words
rs install -y --staged words
ok 'test -e /usr/x'
rs usroverlay --end
no 'test -e /usr/x || touch /usr/x'
refused usroverlay --end
ok 'rpm -q words && zsh -c true && systemctl is-active pcscd.socket'
rs uninstall -y words

step 'an image update waits for its layer'
# Stands in for bootc, which cannot stage anything in a container.
box sh -c 'mkdir -p /run/bin && printf %s "$1" >/run/bin/bootc && chmod +x /run/bin/bootc' sh '#!/bin/sh
echo "$*" >>/run/bootc-calls
case "$*" in
"upgrade --help") echo "--download-only --from-downloaded" ;;
"upgrade --download-only") mkdir -p /run/ostree && touch /run/ostree/staged-deployment ;;
status*) echo "{\"status\":{\"staged\":{\"ostree\":{\"checksum\":\"none\",\"deploySerial\":0}}}}" ;;
esac
'
ok 'systemctl stop rpm-sysext-prepare.path'
ok '! PATH=/run/bin:$PATH rpm-sysext upgrade --bootc'
ok 'grep -x "upgrade --download-only" /run/bootc-calls && ! grep from-downloaded /run/bootc-calls'
ok 'rm -r /run/bin /run/bootc-calls /run/ostree/staged-deployment; systemctl start rpm-sysext-prepare.path'

step 'a merge that fails leaves everything as it was'
# Stands in for the service of psboot's kernel bundle.
ok 'mkdir -p "/run/modules/$(uname -r)" /usr/lib/modules 2>/dev/null
    printf "[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=mount --bind /run/modules /usr/lib/modules\n" \
        >/run/systemd/system/psboot-kernel.service
    systemctl daemon-reload && systemctl start psboot-kernel'
modules='test "$(ls /usr/lib/modules)" = "$(uname -r)"'
ok "$modules"
rs install -y words
ok "$modules"
# An extension on two overlays already, one level more than can be merged.
ok 'mkdir -p /run/q/a/usr/lib/extension-release.d /run/q/b /run/q/u /run/q/w /run/q/m /var/lib/extensions/deep
    echo ID=_any >/run/q/a/usr/lib/extension-release.d/extension-release.deep
    mount -t overlay q -o lowerdir=/run/q/a,upperdir=/run/q/u,workdir=/run/q/w /run/q/m
    mount -t overlay q -o lowerdir=/run/q/m:/run/q/b /var/lib/extensions/deep'
refused install -y dos2unix
ok "$modules"
ok 'umount /var/lib/extensions/deep /run/q/m && rmdir /var/lib/extensions/deep'
# Nothing can be merged with that extension around, which goes for the command as well.
ok 'PATH=/var/lib/rpm-sysext/bin:$PATH; rpm-sysext status | grep "(staged)" && rpm-sysext apply-live'
ok "$modules"
ok 'zsh -c true && test -e /usr/share/dict/words && systemctl is-active pcscd.socket'
no 'command -v dos2unix'
rs uninstall -y words
ok 'systemctl stop psboot-kernel; umount /usr/lib/modules; rm /run/systemd/system/psboot-kernel.service; systemctl daemon-reload'

step 'a layer for another image is neither used nor lost'
ok 'sed -i "s/\"base_id\": \"[0-9a-f]*\"/\"base_id\": \"0000000000000000\"/" /var/lib/rpm-sysext/generations/*/manifest.json'
ok 'systemctl stop systemd-sysext && systemctl restart rpm-sysext-select && systemctl start systemd-sysext'
no 'command -v zsh'
ok 'systemctl start rpm-sysext-rebuild'
ok 'zsh -c true && systemctl is-active pcscd.socket'

step 'the package updates the program'
no 'test -e /usr/libexec/rpm-sysext'
rs install -y /rpm-sysext.rpm
ok 'cmp /usr/libexec/rpm-sysext /var/lib/rpm-sysext/bin/rpm-sysext && ! cmp /run-me /usr/libexec/rpm-sysext'
ok 'test "$(realpath "$(command -v rpm-sysext)")" = /var/lib/rpm-sysext/bin/rpm-sysext'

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
complete() {
    no 'test -e /run/rpm-sysext/stale'
    ok 'test -z "$(systemctl show -P ExecMainStartTimestamp rpm-sysext-rebuild)"'
    ok 'zsh -c true && test -e /usr/share/dict/words && systemctl is-active pcscd.socket'
}
boot /var/next
complete
no 'rpm -q nano'
[[ $(box cat /etc/rpm-sysext/generation) != "$old" ]] || fail 'the prepared layer was not used'
boot
complete
ok 'rpm -q nano'
[[ $(box cat /etc/rpm-sysext/generation) == "$old" ]] || fail 'the old layer was not used again'
# Back on the other image after a change: its old layer is used until a new one is built.
boot /var/next
complete
no 'command -v dos2unix'
rs install -y dos2unix
boot
# `journalctl -b` does not tell apart the boots of a container.
ok 'journalctl _SYSTEMD_INVOCATION_ID="$(systemctl show -P InvocationID systemd-sysext)" | grep "Using extensions" | head -n 1 | grep ", "'
ok 'for i in $(seq 120); do test -e /run/rpm-sysext/stale || exit 0; sleep 1; done; exit 1'
ok 'zsh -c true && command -v dos2unix'
# The socket was up before the new layer was put in place.
ok 'new=$(stat -c %Y /var/lib/extensions/rpm-sysext /var/lib/extensions/rpm-sysext.raw 2>/dev/null)
    up=$(date -d "$(systemctl show -P ActiveEnterTimestamp pcscd.socket)" +%s) && test "$up" -lt "$new"'
# bootc stages an image, and the system restarts at once.
box sh -c 'mkdir -p /run/bin && printf %s "$1" >/run/bin/bootc && chmod +x /run/bin/bootc' sh '#!/bin/sh
echo "{\"status\":{\"staged\":{\"ostree\":{\"checksum\":\"next\",\"deploySerial\":0}}}}"
'
ok 'systemctl set-environment "PATH=/run/bin:$PATH"
    mkdir -p /sysroot/ostree/deploy/default/deploy /run/ostree
    ln -s /var/next /sysroot/ostree/deploy/default/deploy/next.0
    touch /run/ostree/staged-deployment'
boot /var/next
complete
no 'rpm -q nano'
ok 'command -v dos2unix'
boot
complete
rs uninstall -y words dos2unix
ok 'rm -rf /var/next'

step 'copr'
refused copr enable -y no-such-owner/no-such-project
rs install -y --copr "${COPR:-atim/lazygit}" "${COPR_PACKAGE:-lazygit}"
ok "command -v ${COPR_PACKAGE:-lazygit}"
rs uninstall -y "${COPR_PACKAGE:-lazygit}"
rs copr remove "${COPR:-atim/lazygit}"

step 'packages for the platform'
cat >"${TMPDIR:-/tmp}/$name.toml" <<'EOF'
[[set]]
when = { family = "no-such-os" }
packages = ["no-such-package"]

[[set]]
packages = ["words"]
optional = ["no-such-package", "dos2unix"]
expect = ["/usr/bin/dos2unix", "/usr/lib/no-such-file"]

[[set]]
when = { installed = ["no-such-package"] }
packages = ["telnet"]

[[set]]
packages = ["whois", "no-such-package"]

[[set]]
when = { installed = ["nano"] }
repos = ["platform-test"]
packages = ["platform-test"]
replace = ["nan*"]
enable = ["platform-test.service"]

[repo.platform-test]
baseurl = "file:///platform-test"
gpgcheck = 0
priority = 50
EOF
ok 'mkdir -p /run/sysext-packages.d'
$engine cp "${TMPDIR:-/tmp}/$name.toml" "$name:/run/sysext-packages.d/test.toml" || fail 'copying the file'
rm "${TMPDIR:-/tmp}/$name.toml"
reselect() { ok 'systemctl stop systemd-sysext && systemctl restart rpm-sysext-select && systemctl start systemd-sysext'; }
rebuild='/var/lib/rpm-sysext/bin/rpm-sysext internal rebuild-if-stale'
reselect
ok 'test -e /run/rpm-sysext/stale && zsh -c true' # the layer from before until there is a new one
ok "$rebuild"
ok 'zsh -c true && rpm -q words dos2unix'
no 'rpm -q whois'
no 'rpm -q telnet'
ok 'rpm -q platform-test && systemctl is-enabled platform-test && ! ls /etc/yum.repos.d | grep platform'
ok 'timeout 20 sh -c "until systemctl is-active platform-test; do sleep 1; done"'
[[ $(box rpm -q --qf '%{VERSION}' nano) == 0.1 ]] || fail 'nano is not from the repository for the platform'
# The layer needs no loop device, unless something else merges it. Then file managers do not list it.
no 'cat /sys/class/block/loop*/loop/backing_file | grep /lib/rpm-sysext/'
no 'test -e /run/extensions/rpm-sysext || grep /run/rpm-sysext/mounts /proc/self/mountinfo'
ok 'systemctl reload systemd-sysext && zsh -c true'
ok 'test -e /var/lib/extensions/rpm-sysext.raw || exit 0 # a directory
    for l in /sys/class/block/loop*/loop/backing_file; do
        grep /lib/rpm-sysext/ "$l" || continue
        udevadm test --action=change "${l%/loop/backing_file}" 2>&1 | grep UDISKS_IGNORE=1; exit
    done; losetup -a; exit 1'
# The same without a layer from before: programs that run already have the files of the image.
ok 'printf "[Service]\nExecStart=sleep infinity\n" >/run/systemd/system/display-manager.service
    systemctl daemon-reload && systemctl start display-manager'
screen=$(box systemctl show -P InvocationID display-manager)
ok 'sed -i "s/\"base_id\": \"[0-9a-f]*\"/\"base_id\": \"0000000000000000\"/" /var/lib/rpm-sysext/generations/*/manifest.json'
reselect
no 'command -v zsh'
ok "$rebuild"
[[ $(box rpm -q --qf '%{VERSION}' nano) == 0.1 ]] || fail 'the layer did not come back'
[[ $(box systemctl show -P InvocationID display-manager) != "$screen" ]] || fail 'the login screen is the old one'
for note in 'without no-such-package' 'without whois no-such-package' 'no /usr/lib/no-such-file'; do
    ok "rpm-sysext status | grep 'Note: $note'"
done
reselect
no 'test -e /run/rpm-sysext/stale'
rs install -y tmux
ok 'tmux -V && rpm -q words'
rs override remove -y words
no 'rpm -q words'
rs override reset -y words
# What someone asked for does not install anymore, and there is no layer for this image yet.
ok 'cp /var/lib/rpm-sysext/request.json /root/ &&
    sed -i "s/\"tmux\"/\"no-such-package\"/" /var/lib/rpm-sysext/request.json &&
    sed -i "s/\"base_id\": \"[0-9a-f]*\"/\"base_id\": \"0000000000000000\"/" /var/lib/rpm-sysext/generations/*/manifest.json'
reselect
no 'command -v zsh'
no "$rebuild"
ok 'rpm -q words dos2unix && test -e /run/rpm-sysext/stale && grep no-such-package /var/lib/rpm-sysext/request.json'
no 'command -v zsh'
ok 'mv /root/request.json /var/lib/rpm-sysext/'
ok "$rebuild"
ok 'zsh -c true && tmux -V && rpm -q words'
# Nothing is in the way of a single transaction.
at_once() {
    rs "$@"
    [[ $(grep -cx 'Running transaction' <<<"$out") == 1 ]] || fail "not one transaction: $out"
}
platform() {
    box sh -c 'printf "%s\n" "$1" >/run/sysext-packages.d/test.toml' sh '
[[set]]
packages = ["words"]
optional = ["dos2unix"]

[[set]]
repos = ["platform-test"]
packages = ["platform-test"]
'"$1"'
[repo.platform-test]
baseurl = "file:///platform-test"
gpgcheck = 0
priority = 50'
}
platform ''
at_once override remove -y nano
ok 'rpm -q words dos2unix platform-test zsh tmux && ! rpm -q nano'
rs override reset -y nano
platform 'replace = ["nan*"]'
at_once rebuild -y
ok 'rpm -q words dos2unix platform-test zsh tmux'
[[ $(box rpm -q --qf '%{VERSION}' nano) == 0.1 ]] || fail 'nano was not replaced'
ok 'mkdir -p /etc/sysext-packages.d && ln -s /dev/null /etc/sysext-packages.d/test.toml'
rs uninstall -y tmux
no 'rpm -q words'
ok 'rm -r /etc/sysext-packages.d /run/sysext-packages.d'

step 'a package that is only recorded, and another one at the next start'
# Stands in for a boot loader's kernel. Its program is not there, the one of nano stays.
ok 'record() { printf "next = \"/var/platform/b.toml\"\n[[set]]\nrecord = [\"$1.rpm\"]\nunrecord = [\"nan*\"]\n"; }
    mkdir -p /run/sysext-packages.d /var/platform && cd /run/sysext-packages.d &&
    cp "$(ls /platform-test/*/platform-test-0*.rpm)" a.rpm && record a >kernel.toml &&
    cd /var/platform && cp "$(ls /platform-test/*/nano-default-editor-0*.rpm)" b.rpm && record b >b.toml'
reselect
ok "$rebuild"
ok 'rpm -q platform-test zsh && ! rpm -q nano && test -x /usr/bin/nano && ! test -e /usr/bin/platform-test'
ok 'systemctl start rpm-sysext-prepare && rpm -q platform-test'
ok 'cp /var/platform/b.rpm /run/sysext-packages.d/ && cp /var/platform/b.toml /run/sysext-packages.d/kernel.toml'
reselect
no 'test -e /run/rpm-sysext/stale'
ok 'rpm -q nano-default-editor-0.1 zsh && ! rpm -q platform-test && test ! -s /usr/bin/nano-default-editor'

step 'reset leaves /etc as it was'
rs reset -y
ok 'rpm -q nano && ! rpm -q nano-default-editor-0.1' # no layer only for that
no 'command -v zsh || test -e /usr/sbin/httpd'
# Accounts and shells stay on purpose, and so does the file edited above.
left=$(diff <(echo "$before") <(etc) | grep '^[<>]' |
    grep -vE '/etc/(passwd|group|g?shadow|sub[ug]id|shells)-? ' | grep -vE '/etc/httpd(/conf\.d(/welcome\.conf)?)? ' || true)
[[ -z $left ]] || fail "left in /etc: $left"

step 'self-uninstall'
rs self-uninstall -y
ok 'test ! -e /var/lib/rpm-sysext && ! ls /etc/systemd/system /etc/udev/rules.d | grep rpm-sysext'
printf '\nAll good.\n'
