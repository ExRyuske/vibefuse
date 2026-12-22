#!/bin/sh
# Builds the release package for this system into target/dist, with the
# slower, fully optimized `dist` profile:
#   Windows  VibeFuse-<version>-windows-x64.exe, the program itself, and
#            THIRD-PARTY-NOTICES.txt beside it; in Git Bash. Elsewhere
#            `sh scripts/package.sh windows` cross-builds with mingw-w64.
#   Linux    VibeFuse-<version>-linux-<arch>.tar.gz with desktop entry, icon,
#            udev rule, install script and THIRD-PARTY-NOTICES.txt.
# The packages carry THIRD-PARTY-NOTICES.txt, which takes Python 3.
set -eu

cd "$(dirname "$0")/.."
# Release binaries carry no paths of the build machine (they would name its
# user in panic messages).
home=$HOME
here=$(pwd)
if command -v cygpath >/dev/null 2>&1; then
	# Git Bash on Windows: the compiler sees Windows paths.
	home=$(cygpath -w "$HOME")
	here=$(cygpath -w "$here")
fi
RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$home/.cargo=/cargo --remap-path-prefix=$home/.rustup=/rustup --remap-path-prefix=$here=/vibefuse"
export RUSTFLAGS
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
out=target/dist
# Windows may have a python3 that only opens the Microsoft Store.
python=
for candidate in python3 python; do
	if "$candidate" -c "" >/dev/null 2>&1; then
		python=$candidate
		break
	fi
done
if [ -z "$python" ]; then
	echo "Python 3 is needed for THIRD-PARTY-NOTICES.txt" >&2
	exit 1
fi

notices() {
	"$python" scripts/third-party.py "$1/THIRD-PARTY-NOTICES.txt" >/dev/null
}

windows() {
	case "$(uname -s)" in
	MINGW* | MSYS* | CYGWIN*) target=${TARGET:-x86_64-pc-windows-msvc} ;;
	*) target=${TARGET:-x86_64-pc-windows-gnu} ;;
	esac
	# The program is downloaded on its own, so it carries the C runtime
	# instead of needing the Visual C++ redistributable. (MinGW builds use
	# only what comes with Windows anyway.)
	case "$target" in
	*-msvc)
		RUSTFLAGS="$RUSTFLAGS -C target-feature=+crt-static"
		export RUSTFLAGS
		;;
	esac
	cargo build --profile dist --locked --target "$target"

	exe=$out/VibeFuse-$version-windows-x64.exe
	cp "target/$target/dist/vibefuse.exe" "$exe"
	notices "$out"
	echo "$exe"
}

linux() {
	cargo build --profile dist --locked
	case "$(uname -m)" in
	x86_64) arch=x64 ;;
	aarch64 | arm64) arch=arm64 ;;
	*) arch=$(uname -m) ;;
	esac
	staging=$out/VibeFuse-$version-linux-$arch
	archive=$staging.tar.gz
	rm -rf "$staging" "$archive"
	mkdir -p "$staging"
	cp target/dist/vibefuse "$staging/vibefuse"
	cp packaging/linux/cc.yeru.vibefuse.desktop "$staging/"
	cp packaging/linux/99-vibefuse.rules "$staging/"
	cp packaging/linux/vibefuse.conf "$staging/"
	cp packaging/linux/install.sh "$staging/"
	chmod +x "$staging/install.sh"
	mkdir -p "$staging/driver"
	cp -R driver/linux "$staging/driver/linux"
	sed -i "s/^PACKAGE_VERSION=\".*\"/PACKAGE_VERSION=\"$version\"/" "$staging/driver/linux/dkms.conf"
	cp assets/icon-1024.png "$staging/cc.yeru.vibefuse.png"
	cp LICENSE "$staging/"
	notices "$staging"
	tar -czf "$archive" -C "$out" "$(basename "$staging")"
	rm -rf "$staging"
	echo "$archive"
}

case "${1:-$(uname -s)}" in
Linux | linux) linux ;;
MINGW* | MSYS* | CYGWIN* | windows) windows ;;
*)
	echo "usage: sh scripts/package.sh [linux | windows]" >&2
	exit 2
	;;
esac
