# VibeFuse

A control panel for the Arturia MiniFuse 1 audio interface on Linux and Windows.

[Русская версия](README.ru.md)

![VibeFuse](docs/screenshot.png)

- Input settings (INST, +48V, Direct monitor), level meters and the sample rate.
- A mixer with three mixes: Monitor & Phones, Mix 3/4 and Mix 5/6 (via Arturia's driver
  on Windows).
- Effects on the microphone: VST3, VST2 and LADSPA plug-ins; LV2 on Linux.
- Settings are restored every time the interface is connected.
- Presets compatible with MiniFuse Control Center.
- Runs in the system tray. English and Russian.

## Install

Download the latest version from the Releases page.

- **Linux.** Extract `VibeFuse-<version>-linux-<arch>.tar.gz` and run `./install.sh` (installs
  the binary to `~/.local/bin`, icon, and desktop entry). To allow USB access without root,
  install the included `99-vibefuse.rules` into `/etc/udev/rules.d/` and reload udev.
- **Windows 10 or 11.** Install Arturia's MiniFuse Audio Driver first (it comes with
  MiniFuse Control Center). Put the `.exe` in a folder where it will stay and run it. The
  program is not signed, so Windows asks the first time: More info → Run anyway.

## Effects on the microphone

![Effects](docs/effects.png)

Press FX on the input, then Add…. VibeFuse runs VST3, VST2 and LADSPA plug-ins on Input 1,
and LV2 on Linux, top to bottom, then plays the result on the output you choose. Search the
installed list by plug-in name, folder name or format; matching folders expand automatically.
The switch beside each plug-in bypasses it, and Open shows its own window. Its settings are on the
page too, with sliders;
click a value to type one, like `-6 dB` or `50%`. VibeFuse looks for plug-ins in the usual
folders; Folder… adds another one. A chain exports to a file and imports on another computer,
where a missing plug-in is looked for by name.

The effects add the delay a plug-in reports (a limiter's lookahead, say), and the Linux path
keeps a small playback reserve to protect against desktop scheduling jitter:

- **Linux.** The output is any PipeWire / PulseAudio sink (via `pipewire-pulse` or PulseAudio).
  The effects default to blocks of 256 samples (5.3 ms at 48 kHz). Change this in
  Settings → Effects buffer size. Smaller blocks may give lower latency, but with less
  headroom against dropouts. The separate **PipeWire system quantum** setting affects all
  audio apps until PipeWire restarts. **Default** clears that override. Installing or updating
  VibeFuse does not change PipeWire configuration or PulseAudio server buffer limits.
  A stalled or unhealthy stream
  is reopened automatically. Plug-in windows open via X11 / XWayland when `DISPLAY` is available.
- **Windows.** The output is a pair of outputs of Arturia's ASIO driver, at the buffer size
  set in Settings. Out 3/4 come back in the mixer as Virtual 3/4. While the effects are on,
  other programs cannot use ASIO: switch them off to free it.

Plug-ins load into VibeFuse itself, so a faulty one can take it down. One that crashes it
while being looked at is skipped until it changes. Linux LV2 support uses the system Lilv
library (`lilv` on Arch/CachyOS, `liblilv-0-0` on Debian/Ubuntu); other formats work without it.

## Build

```sh
cargo run --release
cargo test
```

`sh scripts/package.sh` builds the release package for your system.
`cargo test -- --ignored installed` runs every effect installed on the computer through the
chain.

Releases go out by themselves: once CI passes on `main` and the program has changed, the
Release workflow raises the patch version, tags it and publishes the Linux and Windows
packages. For a minor or major version, or to release the current one (`none`), run it by
hand in GitHub Actions.

## Privacy

VibeFuse collects nothing. While its window is open it checks
[Arturia's MiniFuse page](https://www.arturia.com/products/audio/minifuse/resources) once a
day for new firmware.

## License

GPL-3.0-or-later, see [LICENSE](LICENSE). The licenses of the components VibeFuse is
built from are in THIRD-PARTY-NOTICES.txt, in the packages and on each release page.

VibeFuse is not affiliated with Arturia. Arturia and MiniFuse are trademarks of Arturia.
VST is a trademark of Steinberg Media Technologies GmbH.
