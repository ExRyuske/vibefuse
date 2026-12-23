#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
app_dir="$data_dir/applications"
icon_dir="$data_dir/icons/hicolor/1024x1024/apps"
user_only=0

for arg in "$@"; do
	case "$arg" in
	--user-only) user_only=1 ;;
	-h | --help)
		echo "usage: sh install.sh [--user-only]"
		exit 0
		;;
	*)
		echo "unknown argument: $arg" >&2
		exit 2
		;;
	esac
done

mkdir -p "$bin_dir" "$app_dir" "$icon_dir"
install -m 755 "$here/vibefuse" "$bin_dir/vibefuse"
install -m 644 "$here/cc.yeru.vibefuse.png" "$icon_dir/cc.yeru.vibefuse.png"
sed "s|^Exec=.*|Exec=$bin_dir/vibefuse|" "$here/cc.yeru.vibefuse.desktop" > "$app_dir/cc.yeru.vibefuse.desktop"
chmod 644 "$app_dir/cc.yeru.vibefuse.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
	update-desktop-database "$app_dir" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
	gtk-update-icon-cache -q -t -f "$data_dir/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed VibeFuse to $bin_dir/vibefuse"

if command -v ldconfig >/dev/null 2>&1 && ! ldconfig -p 2>/dev/null | grep -q 'liblilv-0\.so\.0'; then
	echo "LV2 plug-ins need Lilv. Install it with 'sudo pacman -S lilv' or 'sudo apt install liblilv-0-0'."
	echo "VST3, VST2 and LADSPA plug-ins work without Lilv."
fi

if [ "$user_only" -eq 1 ]; then
	exit 0
fi

drv_dir="$here/driver/linux"
drv_ver=$(sed -n 's/^PACKAGE_VERSION="\(.*\)"/\1/p' "$drv_dir/dkms.conf" | head -n 1)
if [ -z "$drv_ver" ]; then
	echo "Missing PACKAGE_VERSION in $drv_dir/dkms.conf" >&2
	exit 1
fi

run_root() {
	if [ "$(id -u)" -eq 0 ]; then
		"$@"
	else
		sudo "$@"
	fi
}

if [ "$(id -u)" -ne 0 ] && ! command -v sudo >/dev/null 2>&1; then
	echo "sudo not found. To finish system setup as root, run:"
	echo "  install -m 644 '$here/99-vibefuse.rules' /etc/udev/rules.d/99-vibefuse.rules"
	echo "  install -m 644 '$here/vibefuse.conf' /etc/modules-load.d/vibefuse.conf"
	if command -v dkms >/dev/null 2>&1; then
		echo "  rm -rf '/usr/src/vibefuse-usb-$drv_ver' && cp -r '$drv_dir' '/usr/src/vibefuse-usb-$drv_ver'"
		echo "  dkms add 'vibefuse-usb/$drv_ver' && dkms install 'vibefuse-usb/$drv_ver' && dkms autoinstall"
	else
		echo "  make -C '$drv_dir' install"
	fi
	echo "  modprobe vibefuse_usb && udevadm control --reload-rules && udevadm trigger --subsystem-match=usb --attr-match=idVendor=1c75"
	exit 0
fi

echo "Installing udev rule, module autoload config, and kernel helper..."
run_root install -m 644 "$here/99-vibefuse.rules" /etc/udev/rules.d/99-vibefuse.rules
run_root install -m 644 "$here/vibefuse.conf" /etc/modules-load.d/vibefuse.conf

if command -v dkms >/dev/null 2>&1; then
	# Remove any older vibefuse-usb DKMS registrations and stale manual builds.
	old_versions=$(run_root dkms status vibefuse-usb 2>/dev/null | sed -n 's|^vibefuse-usb/\([^,: ]*\).*|\1|p' | sort -u || true)
	for ver in $old_versions; do
		run_root dkms remove -m vibefuse-usb -v "$ver" --all || true
		run_root rm -rf "/usr/src/vibefuse-usb-$ver"
	done
	run_root sh -c 'rm -f /lib/modules/*/updates/vibefuse_usb.ko*'
	run_root rm -rf "/usr/src/vibefuse-usb-$drv_ver"
	run_root cp -r "$drv_dir" "/usr/src/vibefuse-usb-$drv_ver"
	run_root dkms add -m vibefuse-usb -v "$drv_ver"
	run_root dkms install -m vibefuse-usb -v "$drv_ver"
	run_root dkms autoinstall
else
	echo "Warning: dkms is not installed; future kernel updates will require reinstalling vibefuse_usb."
	echo "Install dkms (e.g. 'sudo pacman -S dkms' on Arch/CachyOS or 'sudo apt install dkms' on Debian/Ubuntu) and re-run this script."
	run_root make -C "$drv_dir" install
fi

run_root modprobe vibefuse_usb
run_root udevadm control --reload-rules
run_root udevadm trigger --subsystem-match=usb --attr-match=idVendor=1c75
echo "Done. VibeFuse USB helper is loaded and enabled for boot."
