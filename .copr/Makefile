# COPR runs `make -f .copr/Makefile srpm outdir=DIR` in the checkout. This step has network
# access and root in a Fedora chroot, the builds that follow are offline.
#
# If the version in Cargo.toml has been released, the source is that tag. Otherwise it is the
# current commit, with a release number below the one the final package gets.
SHELL := /bin/bash
.SHELLFLAGS := -euo pipefail -c
.ONESHELL:

outdir ?= $(CURDIR)
top := $(abspath $(dir $(lastword $(MAKEFILE_LIST)))/..)

srpm:
	for c in cargo rpmbuild git; do
		command -v $$c >/dev/null || { dnf -y install cargo rpm-build git-core; break; }
	done
	export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=safe.directory GIT_CONFIG_VALUE_0='*'
	cd '$(top)'
	version=$$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
	if git rev-parse -q --verify "refs/tags/v$$version" >/dev/null; then
		commit=v$$version release=1
	else
		commit=HEAD release=0.$$(TZ=UTC git show -s --format=%cd --date=format-local:%Y%m%d%H%M%S).git$$(git rev-parse --short=7 HEAD)
	fi
	work=$$(mktemp -d); trap 'rm -rf "$$work"' EXIT
	git archive --prefix="rpm-sysext-$$version/" -o "$$work/rpm-sysext-$$version.tar.gz" "$$commit"
	tar -xzf "$$work/rpm-sysext-$$version.tar.gz" -C "$$work"
	cd "$$work/rpm-sysext-$$version"
	mkdir .cargo
	cargo vendor --locked >.cargo/config.toml
	tar -czf "../rpm-sysext-$$version-vendor.tar.gz" vendor .cargo
	{ printf '%%global upstream_version %s\n%%global upstream_release %s\n' "$$version" "$$release"
	  cat rpm-sysext.spec; } >../rpm-sysext.spec
	mkdir -p '$(outdir)'
	rpmbuild -bs --define "_sourcedir $$work" --define "_srcrpmdir $(abspath $(outdir))" \
		--undefine dist ../rpm-sysext.spec
