# cnf-weather-fix (Dynamic Weather & Story Seasons for `cnf`)

Standalone native Rust weather & Story Seasons fix for some game`** (PE timestamp `0x6AF783D4`) running under **`cnf`** (verified on `cnf ee424ca0e9`), loaded via [`scarlettdoppler/cnf-loader`](https://github.com/scarlettdoppler/cnf-loader).

Contains **zero proprietary game files, extracted tables, or external dependencies** (pure Rust `std` + Win32 FFI). All seasonal weather equivalences and subseason hashes are read dynamically at runtime from the game's own in-memory tables.

---

## Why a `cnf`-specific build is needed

`cnf` (`ee424ca0e9`) already installs 4 internal hooks in the weather subsystem (`0x142370C10`, `0x142370E40`, `0x1423710A0`, `0x142371B40`), which causes unmodified `larp` hook tables to collide on function prologues, while still leaving the main `1.0.2.1` weather & season bugs unpatched.

`cnf-weather-fix` leaves `cnf.exe`'s 4 built-in hooks intact and installs the **8 missing fixes** right at the title entry point (after `cnf` finishes mapping and patching the title at `0x140000000`, before any game thread runs):

1. **`SET_WEATHER_TYPE` overtime `bPersist=0` lock leak (`0x3E95141`)** — 3-byte surgical patch (`mov r8b, 1` -> `mov r8b, bl`) so timed weather transitions no longer permanently lock `persist_after_overtime = 1`.
2. **Seasonal `DayPattern` equivalence lookup & `day_offset >= 0` guard (`0x2370A60`)** — remaps generic/seasonal weather IDs across subseasons and prevents negative `day_offset` from wrapping `1970-01-XX` into `1969`.
3. **Mid-overtime `CLEAR_WEATHER_TYPE_PERSIST` cleanup (`0x3EB8510`)** — clears `persist_after_overtime` when called mid-transition.
4. **Day-0 unsigned `(day_idx - 1) % num_days` wraparound fix (`0x2370F00`)** — prevents out-of-bounds/garbled previous-day pattern lookups on day 0 of a subseason schedule.
5. **`_RESET_WEATHER_OVERRIDES` implementation (`0x3E8FC40`)** — implements the build's empty stub so script cleanup paths properly release residual locks and freezes.
6. **Story Seasons chapter sync (`0x2370F50` / `0x2880D50`)** — automatically advances the active season/subseason (`Winter 1` -> `Winter 2` -> `Spring 1` -> `Spring 2` -> `Summer` -> `Autumn`) as you progress through Story Chapters 1–5 or load a save stuck on Chapter 1 Winter. Never demotes seasons and never overrides mission-specific weather.
7. **Trainer-aware orphaned-lock watchdog & smooth blend (`0x2370F50`, improved in v0.1.1)** — tracks lock provenance so orphaned locks left behind after missions (15s grace) or baked into old saves (30s grace on load) smoothly blend back into scheduled dynamic weather over 25 seconds, while **manual weather chosen in free roam via a trainer (e.g. ViceMenu)** is recognized and kept active indefinitely (configurable in `cnf_weather_fix.ini`).

> **Note on South Florida seasons:** One in-game day is ~48 real-time minutes, and Prologue / Chapter 1 takes place in **Winter** (South Florida's dry season — predominantly sunny/partly cloudy with occasional fog or light showers across its 55-day schedule). Frequent afternoon downpours, heavy rain, and thunderstorms ramp up in **Spring**, **Summer**, and **Autumn** (Chapters 2–5).

---

## Requirements

- **`cnf`** (tested on `ee424ca0e9`) with title build **`1.0.2.1`** (`PE 0x6AF783D4`).
- **[`scarlettdoppler/cnf-loader`](https://github.com/scarlettdoppler/cnf-loader) v0.3.0+** (`avrt.dll` / `cnf-mods.exe`).

---

## Installation

### Option A — Using `cnf-mods.exe` (cnf-loader v0.3.0+)
1. Install the loader in `cnf-mods.exe`.
2. Drag and drop `cnf-weather-fix-v0.1.0.zip` (or `cnf_weather_fix.dll`) onto the `cnf-mods.exe` window.
3. Launch the game normally via `launch.cmd`.

### Option B — Manual install
1. Place `avrt.dll` from [`scarlettdoppler/cnf-loader`](https://github.com/scarlettdoppler/cnf-loader/releases) into `cnf`'s `bin\` folder (next to `cnf.exe`).
2. Create `bin\mods\` and put `cnf_weather_fix.dll` inside:
   ```text
   bin\
     cnf.exe
     avrt.dll
     mods\
       cnf_weather_fix.dll
   ```
3. Launch the game normally via `launch.cmd`.

### Verifying it works
Check `bin\mods\cnf_weather_fix.log` after launching:
```text
[cnf-weather-fix] Installed 8/8 weather & Story Seasons hooks on title @ 0x140000000 (PE 0x6af783d4; 4 companion hooks already active in cnf.exe)
[cnf-weather-fix] Weather engine online: active=(0, 0) [Winter 1 (Prologue/Start)], schedule=55 days, DOY=349, story_chapter=0 (min_rank=0)
```

To temporarily disable without removing the file, either toggle it off in `cnf-mods.exe`, rename it to `cnf_weather_fix.dll.disabled`, or set `CNF_WEATHER_FIX=0`.

---

## Building from Source

Requires Rust (`x86_64-pc-windows-msvc`):

```sh
cargo test
cargo build --release
```

Output: `target\release\cnf_weather_fix.dll`.

---

## License & Credits

Licensed under **GNU General Public License v3.0 or later (`GPL-3.0-or-later`)** — see [`LICENSE`](LICENSE).

- **[`sov87/larp-weather-fix`](https://github.com/sov87/larp-weather-fix)** (`sov87`) — upstream `1.0.2.1` dynamic weather engine research, RVA table, and Rust fix logic (GPL-3.0-or-later).
- **[`viper-mods/mod-weather-fix`](https://github.com/viper-mods/mod-weather-fix)** (VIper Community, `bobinson`, `MJRDBAGJINX`, `KingSupremeLIVE!`, `YashSwaraj`) & PS5 VI-Patch *"Weather fix"* authors (`ZiZc3`, `TaPiOn-`, `idarius`) — Story Seasons chapter-to-season progression research (GPL-3.0-or-later).
- **[`scarlettdoppler/cnf-loader`](https://github.com/scarlettdoppler/cnf-loader)** (`scarlettdoppler`) — `cnf` mod loader and entry-point notification hook.
