# Set by .copr/Makefile
%{!?upstream_version: %global upstream_version 0}
%{!?upstream_release: %global upstream_release 1}

# The release profile strips the binary
%global debug_package %{nil}
# With an explicit target, RUSTFLAGS leave proc macros alone
%global triple %{_arch}-unknown-linux-gnu
%global static -C target-feature=+crt-static -C link-arg=-Wl,-z,relro,-z,now

Name:           rpm-sysext
Version:        %{upstream_version}
Release:        %{upstream_release}%{?dist}
Summary:        Package layering for bootc hosts, built on dnf and systemd-sysext

# Including the crates that are linked in
License:        (Apache-2.0 OR MIT) AND MIT AND (Unlicense OR MIT) AND (Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT)
URL:            https://github.com/psboot-dev/rpm-sysext
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

ExclusiveArch:  x86_64 aarch64
BuildRequires:  cargo >= 1.85
BuildRequires:  gcc
# A copy of the program outlives image updates and rollbacks, so it cannot depend on the C
# library of the image it was built for.
BuildRequires:  glibc-static

Requires:       dnf
Requires:       systemd >= 257
Requires:       util-linux

%description
rpm-ostree style package layering for bootc hosts. dnf resolves and installs packages into a
layer, which systemd-sysext merges over /usr. Layers for new images are built before they boot.

Run `rpm-sysext self-install` once to set up a host.

%prep
%autosetup -a 1

%build
export RUSTFLAGS="%{static}"
cargo build --release --offline --locked --target %{triple}

%install
install -Dpm 0755 target/%{triple}/release/%{name} %{buildroot}%{_libexecdir}/%{name}
mkdir -p %{buildroot}%{_bindir}
ln -s ../libexec/%{name} %{buildroot}%{_bindir}/%{name}

%check
export RUSTFLAGS="%{static}"
cargo test --release --offline --locked --target %{triple}
if readelf -d target/%{triple}/release/%{name} | grep NEEDED; then exit 1; fi

%files
%license LICENSE-APACHE LICENSE-MIT
%doc README.md
%{_bindir}/%{name}
%{_libexecdir}/%{name}
