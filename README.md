<p align="center"><img src="assets/icon.svg" width="96" alt=""></p>

# Silent Performance for OMEN by day

A lightweight Windows tray app that turns a gaming laptop into a quiet, cool and stable machine with minimal performance loss.

It replaces OMEN Gaming Hub, a CPU tuning tool and a GPU overclocking tool with one small program for fan control, temperature and power limits, GPU tuning and live monitoring.

## Supported devices

| Laptop | Board | Support |
|---|---|---|
| HP OMEN 15-en1xxx (2021, AMD Ryzen 5000H, NVIDIA RTX 30) | HP 88D1 | Full control |
| Any other computer | | Monitoring only |

Fan, BIOS, CPU and GPU commands differ between laptop models, and a wrong one can stop the fans or overheat the machine. Every setting the app changes was verified on the board above, so **on any other computer the app changes nothing**: it shows temperatures, loads, power, fan speeds and FPS (window, overlay and quick menu), while fan, mode, CPU, GPU and power plan settings are hidden and the parts that would write them refuse to run.

Want your laptop supported? Open an issue with its board maker and id, which this PowerShell command shows:

```powershell
Get-CimInstance Win32_BaseBoard | Select-Object Manufacturer, Product
```

## Install

1. Download `SilentPerformance-<version>-setup.exe` from [Releases](https://github.com/dogukanaycicek/silent-performance/releases) and run it. The installer is not code-signed, so Windows SmartScreen may warn about it: choose **More info**, then **Run anyway**.
2. On a supported laptop, install [PawnIO](https://pawnio.eu) (a free, signed driver) for the CPU power and temperature limits. The installer offers to open its page when it is missing. Fans and GPU settings work without it.
3. Close OMEN Gaming Hub and other tuning tools (UXTU, MSI Afterburner, OmenMon): they change the same settings. The app names them when they run.

The app starts with Windows in the tray (this can be turned off in Settings) and opens from the Start menu without a UAC prompt: it runs through its own Task Scheduler task with administrator rights, which fan and power control need.

To uninstall, use Windows Settings → Apps. The uninstaller removes the app's tasks and Start menu shortcut, and asks before deleting your settings and the log.

## Features

- Live monitoring: CPU and GPU temperature, load and power, memory, and fan speeds, with graphs
- Modes (Quiet, Balanced, Game, Max), each with its own profiles, such as CPU-heavy and GPU-heavy for games; your own profiles can be added
- Separate profile choice on the charger and on battery
- Fan curves that keep the BIOS from taking the fans back, with an emergency full-speed mode
- CPU temperature and power limits, re-applied when other software overwrites them
- CPU turbo on/off and a highest CPU clock per profile, offered within the range the CPU itself reports; set through the Windows power plan, whose own values come back when the app ends
- GPU power level (80 W / 100 W) and a soft temperature target (70–85 °C): fans first, then small clock reductions
- GPU overclocking and undervolting per profile: a core clock limit plus core and memory clock offsets, saved with their own button; set again by itself if the graphics driver restarts after a crash
- Game detection: games in Steam, Epic, GOG and Xbox app folders switch to their profile when they start and back when they close; the profile picked during a game is remembered for it
- In-game overlay (Ctrl+Shift+O) that does not inject into the game and shows only while a game is in front: position, layout, size, colors and shown values are adjustable, and FPS is counted for DirectX 10, 11 and 12 games
- Input latency in the overlay and the quick menu, for games with NVIDIA Reflex (the "PC Latency" of NVIDIA's own overlay)
- Quick menu (Ctrl+Shift+M) over the game: modes, profiles, live values and graphs
- Mode shortcuts: Ctrl+Shift+1/2/3/4 for Quiet, Balanced, Game and Max; every shortcut can be changed in Settings
- Efficiency mode for background apps while a game runs: they get less CPU time and give up memory before the game does; apps playing sound are left alone
- Warning when another program keeps changing the CPU limits or has changed the GPU clocks
- English and Turkish interface, following the Windows language by default

> The overlay is visible in windowed and borderless games, not in exclusive full screen. If multiplane overlay (MPO) is turned off in Windows (`OverlayTestMode` under `HKLM\SOFTWARE\Microsoft\Windows\Dwm`), any window over a game, this overlay included, costs some FPS and adds input lag. The Overlay tab says so when it is off.

## Safety

- If the app quits, stops or crashes, fans return to BIOS automatic control, the GPU clock limit and offsets are removed, and the power plan's own CPU turbo and clock values are put back. A small watchdog process does this even when the app is killed.
- Every user-adjustable limit has hard caps, and the app never sends the fan level that would stop the fans.
- On computers that are not supported, nothing is changed (see above).

## Planned features

- Keyboard lighting
- A separate, gentler fan curve for the CPU temperature

## Building from source

Requirements: Windows 10 or 11 (64-bit) and the stable [Rust](https://rustup.rs) toolchain for MSVC.

```powershell
cargo build --release
```

The program is `target\release\silent-performance.exe`. It asks for administrator rights when started directly; once started, it sets up its own launch task and Start menu shortcut.

- Tests: `cargo test` (the hardware parts are tested through the library, which needs no administrator rights).
- Installer: compile `installer\silent-performance.iss` with [Inno Setup 6](https://jrsoftware.org/isinfo.php); it is written to `target\installer`.
- Icon: edit `assets\icon.svg`, then run `assets\build-icon.ps1` to render the `.ico` and `.png` files.

## License

Silent Performance is free software under the [GNU General Public License v3.0 or later](LICENSE).

It includes the RyzenSMU module of [PawnIO.Modules](https://github.com/namazso/PawnIO.Modules) (LGPL-2.1-or-later), see [third_party/pawnio-modules](third_party/pawnio-modules).

## Disclaimer

Not affiliated with or endorsed by HP, AMD or NVIDIA. OMEN is a trademark of HP Inc. Changing fan, power and temperature settings is at your own risk.
