#!/bin/sh
# Builds the RPM the way COPR does. Runs in a throw-away container of the target system with
# the checkout in the current directory: build-rpm.sh OUTDIR
set -eux
. /etc/os-release
crb=
[ "$ID" = almalinux ] && crb=--enablerepo=crb
dnf -y install --setopt=install_weak_deps=0 $crb make git-core cargo rpm-build gcc glibc-static
make -f .copr/Makefile srpm outdir=/tmp/srpm
rpmbuild --rebuild --define '_topdir /tmp/rb' /tmp/srpm/*.src.rpm
cp /tmp/rb/RPMS/*/*.rpm "$1"
