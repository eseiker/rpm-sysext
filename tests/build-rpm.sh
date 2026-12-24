#!/bin/sh
# Builds the RPM the way COPR does. Runs in a throw-away container of the target system with
# the checkout in the current directory: build-rpm.sh OUTDIR
set -eux
export HOME=/tmp # /root dangles in a bootc image that has not booted
crb=
if grep -q '^ID="almalinux"' /etc/os-release; then crb=--enablerepo=crb; fi
dnf -y install --setopt=install_weak_deps=0 $crb make git-core cargo rpm-build gcc glibc-static createrepo_c
make -f .copr/Makefile srpm outdir=/tmp/srpm
rpmbuild --rebuild --define '_topdir /tmp/rb' /tmp/srpm/*.src.rpm
cp /tmp/rb/RPMS/*/*.rpm "$1"

# A repository for the tests: a package with a unit, and a very old nano. Fedora has a second
# package that needs the same version of it.
mkdir -p "$1/repo"
for name in platform-test nano nano-default-editor; do
    cat >/tmp/$name.spec <<EOF
%global debug_package %{nil}
Name: $name
Version: 0.1
Release: 1
Summary: For tests
License: MIT
%description
%install
mkdir -p %{buildroot}/usr/bin %{buildroot}/usr/lib/systemd/system
printf '#!/bin/sh\n' >%{buildroot}/usr/bin/$name
printf '[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/usr/bin/true\n[Install]\nWantedBy=multi-user.target\n' \
    >%{buildroot}/usr/lib/systemd/system/$name.service
%files
%attr(755, root, root) /usr/bin/$name
/usr/lib/systemd/system/$name.service
EOF
    rpmbuild -bb --define '_topdir /tmp/rb' --define "_rpmdir $PWD/$1/repo" /tmp/$name.spec
done
createrepo_c "$1/repo"
