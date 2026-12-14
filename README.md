# PC Temp

<img src="assets/pctemp.png" width="96" alt="PC Temp icon">

A tiny borderless Windows widget that shows CPU and GPU temperatures, and optionally load, memory, disk, battery and network readings and the local and UTC time.

Readings come from [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) (LHM) through its built-in web server (`http://localhost:8085/data.json`), so the widget doesn't need admin rights or drivers. (LHM 0.9.6 no longer has a WMI provider.)

## Build

The widget is built from WSL or Linux, cross-compiled for Windows. One-time setup (Debian/Ubuntu):

```sh
sudo apt install mingw-w64                 # the Windows linker and resource compiler
rustup target add x86_64-pc-windows-gnu    # Rust for that target
```

Then, from the repository folder:

```sh
cargo build --release
```

The program is `target/x86_64-pc-windows-gnu/release/pctemp.exe`. It is a single file with no installer and nothing else to copy.

To run the tests (they run the Windows test program through WSL interop): `cargo test --release`.

## Install

1. **Copy the program** somewhere it can stay, for example `%LOCALAPPDATA%\Programs\PcTemp`. From WSL:

   ```sh
   dest="$(wslpath "$(cmd.exe /c 'echo %LOCALAPPDATA%' 2>/dev/null | tr -d '\r')")/Programs/PcTemp"
   mkdir -p "$dest" && cp target/x86_64-pc-windows-gnu/release/pctemp.exe "$dest/"
   ```

2. **Start it with Windows** (optional): press <kbd>Win</kbd>+<kbd>R</kbd>, type `shell:startup`, and in the folder that opens, right-click → *New → Shortcut* pointing to `pctemp.exe`. If LHM uses a port other than 8085, add it after the path in the shortcut: `...\pctemp.exe 9000`.

3. **Set up LibreHardwareMonitor** (below), then run `pctemp.exe`.

To update, right-click → *Check for updates…* (below). Or by hand: exit the widget (right-click → *Exit*), copy the new `pctemp.exe` over the old one, and start it again; `./install.sh` does this when you build from source. To uninstall, delete `pctemp.exe`, its startup shortcut, and `%APPDATA%\PcTemp` (the saved settings).

## Set up LibreHardwareMonitor

The temperatures and other readings come from LHM; the clocks work without it.

1. Download [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor/releases) and run it once as administrator.
2. Turn on **Options → Remote Web Server → Run** (default port 8085, leave authentication off).
3. Turn on **Options → Run On Windows Startup** and, if you like, **Start Minimized** and **Minimize To Tray**.

## Using it

- By default it's a single row small enough to sit on a window's title bar: 26 px high, 78 px wide per reading plus 8 px between (CPU and GPU: 164 px), scaled with your display. When it grows it slides left rather than run off the screen.
- **Drag** anywhere on it to move it. The position is saved in `%APPDATA%\PcTemp\pos.txt`.
- **Right-click** for *Start LibreHardwareMonitor*, *Locate LibreHardwareMonitor…*, *Always on top*, *Show*, *Shape*, *Check for updates…* and *Exit*.
  *Start* runs LHM as administrator (you'll get a UAC prompt). It looks for `LibreHardwareMonitor.exe` in the saved location, next to `pctemp.exe`, under Program Files / `%LOCALAPPDATA%\Programs`, and in winget's package folder; if it can't find it, it asks you once and remembers the choice in `%APPDATA%\PcTemp\lhm.txt`.
- **Show** picks the readings, any mix at once (CPU and GPU temperature by default):

  | Menu item | Label | Shows | Colour |
  |---|---|---|---|
  | CPU / GPU temperature | CPU / GPU | °C | see below |
  | CPU load | LOAD | % busy | green, amber at 75%, red at 95% |
  | GPU load | GPU% | % busy (D3D 3D on Intel integrated graphics) | same as LOAD |
  | Memory used | RAM | % in use | amber at 85%, red at 95% |
  | Disk free space | FREE | GB (or TB) free on the first drive LHM lists | by how full the drive is, like RAM |
  | Disk temperature | DISK | °C | amber at 55 °C, red at 70 °C |
  | Battery charge | BAT | % | amber at 20%, red at 10% |
  | Network download | NET | K/M bytes per second, busiest adapter | plain |
  | Current time | TIME | local time, 24-hour HH:MM | plain |
  | UTC time | UTC | UTC, 24-hour HH:MM | plain |

  A reading your PC doesn't have (no GPU, no battery) is skipped, and the last ticked reading can't be unticked. The clocks come from Windows, not LHM, so they keep going when LHM isn't running.
- **Shape** swaps the row for one outline per reading, with the label and value inside: *Cat* (the head from the kat* app icons), *Oval*, *Flame*, *Heart*, *Skunk*. The window is cut to the outlines with no frame, so only the shapes show, side by side. *Rounded rectangle* is the single row with much rounder corners, and *Single row* goes back to the default.
- Temperature colours fade gradually: green, then amber, then red. GPUs throttle sooner than CPUs, so the GPU has lower thresholds:

  | | Green up to | Full amber at | Full red at |
  |---|---|---|---|
  | CPU | 60 °C | 70 °C | 85 °C |
  | GPU | 55 °C | 65 °C | 80 °C |

  Between those points the colour blends smoothly, for example orange halfway between amber and red.
- **Check for updates…** asks GitHub for the latest release; it's the only time the widget goes online. If there's a newer version it offers to install it: it downloads `pctemp.exe`, checks it against the SHA-256 checksum GitHub publishes for the release, puts it in place of the running copy (the old one is kept as `pctemp.exe.old` until the next start) and restarts with the same settings. This needs `pctemp.exe` to be in a folder you can write to, such as `%LOCALAPPDATA%\Programs\PcTemp`.
- It shows `LHM: no data` when it can't reach LHM's web server, and `--` for a sensor it can't find.

## App icon

The icon is generated by `python3 assets/make_icon.py` (needs Pillow) and embedded in the program via `pctemp.rc` and `build.rs`.
