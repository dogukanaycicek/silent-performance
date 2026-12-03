# Silent Performance by day

A lightweight Windows tray app that turns a gaming laptop into a quiet, cool and stable machine with minimal performance loss.

It replaces OMEN Gaming Hub with one small program for fan control, temperature and power limits, and live monitoring.

> Status: early development. Not ready for use yet.

## Compatibility

| Laptop | Support |
|---|---|
| HP OMEN with AMD Ryzen CPU + NVIDIA GeForce GPU | Full support. Developed and tested on OMEN 15-en1xxx (board 88D1, Ryzen 7 5800H, RTX 3060 Laptop). |
| HP Victus with AMD Ryzen CPU + NVIDIA GeForce GPU | Expected to work (same HP BIOS interface), not tested yet. |
| HP OMEN with Intel CPU | Works differently: fan, mode and GPU features use the same HP and NVIDIA interfaces, but Intel CPU power and temperature limits need separate code and are not supported yet. |
| Other brands | Not supported for fan control. |

## What works now

- Live monitoring: CPU and GPU temperature, load and power, and fan speeds, with graphs
- Modes (Quiet, Balanced, Game, Max), each with its own profiles, such as CPU-heavy and GPU-heavy for games; your own profiles can be added
- Separate profile choice on the charger and on battery
- Fan curves that keep the BIOS from taking the fans back, with an emergency full-speed mode
- CPU temperature and power limits, re-applied when other software overwrites them
- CPU turbo on/off and a highest CPU clock per profile, offered within the range the CPU itself reports; set through the Windows power plan, whose own values come back when the app ends
- GPU power level (80 W / 100 W) and a soft temperature target (70–85 °C): fans first, then small clock reductions
- GPU overclocking and undervolting per profile: a core clock limit plus core and memory clock offsets, saved with their own button; set again by itself if the graphics driver restarts after a crash
- Game detection: games in Steam, Epic, GOG and Xbox app folders switch to their profile when they start and back when they close; the profile picked during a game is remembered for it
- In-game overlay (Ctrl+Shift+O) that does not inject into the game: position, layout, size, colors and shown values are adjustable, and FPS is counted for DirectX 10, 11 and 12 games
- Input latency in the overlay and the quick menu, for games with NVIDIA Reflex (the "PC Latency" of NVIDIA's own overlay)
- Quick menu (Ctrl+Shift+M) over the game: modes, profiles, live values and graphs
- Mode shortcuts: Ctrl+Shift+1/2/3/4 for Quiet, Balanced, Game and Max
- Efficiency mode for background apps while a game runs: they get less CPU time and give up memory before the game does; apps playing sound are left alone
- Warning when another program keeps changing the CPU limits or has changed the GPU clocks, whichever program it is; known tuning software that is running (OMEN Gaming Hub, UXTU, MSI Afterburner, OmenMon) is named
- English and Turkish interface, following the Windows language by default
- Starts with Windows in the tray without a UAC prompt

> The overlay is visible in windowed and borderless games, not in exclusive full screen. If multiplane overlay (MPO) is turned off in Windows (`OverlayTestMode` under `HKLM\SOFTWARE\Microsoft\Windows\Dwm`), any window over a game, this overlay included, costs some FPS and adds input lag. The Overlay tab says so when it is off.

## Planned features

- A separate, gentler fan curve for the CPU temperature
- Keyboard lighting

## Safety

- If the app stops or crashes, fans return to BIOS automatic control, the GPU clock limit and offsets are removed, and the power plan's own CPU turbo and clock values are put back.
- All user-adjustable limits have hard caps.

## Disclaimer

Not affiliated with or endorsed by HP, AMD or NVIDIA. OMEN and Victus are trademarks of HP Inc. Changing fan, power and temperature settings is at your own risk.
