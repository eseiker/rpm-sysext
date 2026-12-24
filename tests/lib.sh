# shellcheck shell=bash disable=SC2154
# Starts a bootc image with systemd as init and a read-only /usr. Sourced with `image`, `binary`
# and `tool` set.
name=$tool-test-$$
engine=${ENGINE:-podman}

cleanup() { $engine rm -fv "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

$engine run -d --name "$name" --privileged --stop-signal SIGRTMIN+3 --volume /var --volume "$(realpath "$binary"):/run-me:ro" \
    ${ENGINE_ARGS:-} --entrypoint /bin/sh "$image" -c \
    'for u in NetworkManager systemd-networkd systemd-networkd-wait-online systemd-resolved firewalld; do ln -sf /dev/null /etc/systemd/system/$u.service; done
     dns=$(cat /etc/resolv.conf); if [ -L /etc/resolv.conf ]; then rm /etc/resolv.conf; echo "$dns" >/etc/resolv.conf; fi
     mount --make-rshared / && mount --bind "$(cat /var/boot 2>/dev/null)/usr" /usr && mount -o remount,ro,bind /usr &&
     exec /sbin/init' >/dev/null

box() { $engine exec "$name" "$@"; }
step() { printf '\n=== %s\n' "$*"; }
fail() {
    local log
    box sh -c "systemctl --no-pager --no-legend list-units --failed; journalctl --no-pager -o cat -n 40 -u '$tool-*' -u systemd-sysext -u 'pcscd.*'; systemctl status --no-pager pcscd.service pcscd.socket polkit.service; systemctl list-dependencies --reverse --no-pager pcscd.service" >&2 || true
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
    printf '$ %s %s\n' "$tool" "$*"
    out=$(box "$tool" "$@" 2>&1) || { printf '%s\n' "$out"; fail "$tool $*: $(tail -n 25 <<<"$out")"; }
}
refused() {
    printf '$ %s %s (must fail)\n' "$tool" "$*"
    if box "$tool" "$@" >/dev/null 2>&1; then fail "$tool $* should have failed"; fi
}
ok() {
    local said
    said=$(box sh -c "$1" 2>&1) || fail "$1: $(tail -n 5 <<<"$said")"
}
no() { if box sh -c "$1" >/dev/null 2>&1; then fail "should not hold: $1"; fi; }
etc() { box find /etc -xdev ! -path '/etc/systemd/system*' ! -name ld.so.cache -printf '%p %y %m %u:%g %s\n' | sort; }

started() {
    for _ in $(seq 60); do
        case $(box systemctl is-system-running 2>/dev/null || true) in running | degraded) return ;; esac
        sleep 1
    done
    fail 'systemd did not start in the container'
}
# Reboot into the image unpacked in this directory, or the original one. Like with bootc, /var
# stays. /etc stays as well, which is what bootc arranges when it updates.
boot() {
    printf 'boot %s\n' "${1:-the original image}"
    box sh -c "echo '${1:-}' >/var/boot"
    $engine restart --time 60 "$name" >/dev/null
    started
}

started
