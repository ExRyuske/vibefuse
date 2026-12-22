#!/bin/sh
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
bin_dir="${XDG_BIN_HOME:-$HOME/.local/bin}"
data_dir="${XDG_DATA_HOME:-$HOME/.local/share}"
app_dir="$data_dir/applications"
icon_dir="$data_dir/icons/hicolor/1024x1024/apps"

mkdir -p "$bin_dir" "$app_dir" "$icon_dir"
install -m 755 "$here/vibefuse" "$bin_dir/vibefuse"
install -m 644 "$here/cc.yeru.vibefuse.png" "$icon_dir/cc.yeru.vibefuse.png"
install -m 644 "$here/cc.yeru.vibefuse.desktop" "$app_dir/cc.yeru.vibefuse.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
	update-desktop-database "$app_dir" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
	gtk-update-icon-cache -q -t -f "$data_dir/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed VibeFuse to $bin_dir/vibefuse"
echo "To allow USB access without root, install the udev rule:"
echo "  sudo install -m 644 '$here/99-vibefuse.rules' /etc/udev/rules.d/99-vibefuse.rules && sudo udevadm control --reload-rules && sudo udevadm trigger"
