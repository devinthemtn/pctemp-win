# PC Temp

A tiny borderless Windows widget that shows CPU and GPU temperatures.

Temperatures come from [LibreHardwareMonitor](https://github.com/LibreHardwareMonitor/LibreHardwareMonitor) (LHM) through its built-in web server (`http://localhost:8085/data.json`), so the widget doesn't need admin rights or drivers. (LHM 0.9.6 no longer has a WMI provider.)

## Setup (Windows)

1. Download LibreHardwareMonitor and run it once as administrator.
2. In LHM, turn on **Options → Remote Web Server → Run** (default port 8085, leave authentication off).
3. Also turn on **Options → Run On Windows Startup** and, if you like, **Start Minimized** and **Minimize To Tray**.
4. Run `pctemp.exe`. If you changed LHM's port, pass it as an argument: `pctemp.exe 9000`.

## Using it

- **Drag** anywhere on it to move it. The position is saved in `%APPDATA%\PcTemp\pos.txt`.
- **Right-click** for *Always on top* and *Exit*.
- Colours: green < 70 °C, amber 70–84 °C, red ≥ 85 °C.
- It shows `LHM: no data` when it can't reach LHM's web server, and `--` for a sensor it can't find.

## Build (from WSL/Linux)

Needs `rustup target add x86_64-pc-windows-gnu` and `mingw-w64`.

```sh
cargo build --release   # -> target/x86_64-pc-windows-gnu/release/pctemp.exe
cargo test --release    # runs the Windows test exe via WSL interop
```
