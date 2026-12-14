#!/usr/bin/env bash
# Build PC Temp and install it for the current Windows user, from WSL.
#
#   ./install.sh            build, copy to %LOCALAPPDATA%\Programs\PcTemp, start it
#   ./install.sh --startup  also add a shortcut so it starts with Windows
#
# Also works for updating: a running copy is closed before it is replaced.
set -euo pipefail
cd "$(dirname "$0")"

startup=0
[[ "${1:-}" == "--startup" ]] && startup=1

# 1. Build the Windows program (needs mingw-w64 and the x86_64-pc-windows-gnu target).
cargo build --release
exe=target/x86_64-pc-windows-gnu/release/pctemp.exe

# 2. Close a running copy so it can be overwritten.
if tasklist.exe /FI "IMAGENAME eq pctemp.exe" 2>/dev/null | grep -qi pctemp.exe; then
    echo "Closing the running widget..."
    taskkill.exe /IM pctemp.exe >/dev/null 2>&1 || taskkill.exe /F /IM pctemp.exe >/dev/null
    sleep 1
fi

# 3. Copy it to %LOCALAPPDATA%\Programs\PcTemp.
localappdata="$(cmd.exe /c 'echo %LOCALAPPDATA%' 2>/dev/null | tr -d '\r')"
dest="$(wslpath "$localappdata")/Programs/PcTemp"
mkdir -p "$dest"
cp "$exe" "$dest/"
win_exe="$localappdata\\Programs\\PcTemp\\pctemp.exe"
echo "Installed $win_exe"

# 4. Optional: start with Windows (shortcut in the Startup folder).
if (( startup )); then
    powershell.exe -NoProfile -Command "
        \$s = (New-Object -ComObject WScript.Shell).CreateShortcut(
            [Environment]::GetFolderPath('Startup') + '\\PC Temp.lnk');
        \$s.TargetPath = '$win_exe';
        \$s.WorkingDirectory = '$localappdata\\Programs\\PcTemp';
        \$s.Save()"
    echo "Added a startup shortcut."
fi

# 5. Start it.
powershell.exe -NoProfile -Command "Start-Process '$win_exe'" </dev/null >/dev/null 2>&1
echo "Started PC Temp. It needs LibreHardwareMonitor's web server (Options > Remote Web Server > Run) for readings."
