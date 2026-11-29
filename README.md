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

## Planned features

- Live monitoring: CPU and GPU temperature, clock, usage and power; fan speeds; RAM and VRAM
- Profiles (Quiet, Game, Max) with automatic switching when a game starts
- Fan curves with a normal ceiling and an emergency ceiling, plus a quiet-first option
- CPU temperature limit (70–105 °C) and power limits
- GPU power level (80 W / 100 W) and a soft temperature target (70–85 °C): fans first, then small clock reductions
- Per-game overrides (for example, GPU at 80 W in CPU-heavy games)
- In-game overlay that does not inject into the game
- Conflict detector and clean uninstall helper for overlapping tools
- Windows efficiency mode and memory trimming for background apps while gaming
- GPU memory overclock and undervolt page with explanations
- Keyboard lighting

## Safety

- If the app stops or crashes, fans return to BIOS automatic control.
- All user-adjustable limits have hard caps.

## Disclaimer

Not affiliated with or endorsed by HP, AMD or NVIDIA. OMEN and Victus are trademarks of HP Inc. Changing fan, power and temperature settings is at your own risk.
