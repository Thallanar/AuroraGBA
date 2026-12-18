<p align="center">
  <img src="docs/images/auroragba-logo.png" alt="AuroraGBA logo" width="320">
</p>

<p align="center">
  <b>A Game Boy Advance emulator written in Rust, with a built-in Shiny Hunter mode.</b><br>
  Desktop (Linux · Windows) and Android, sharing one emulation core.
</p>

<p align="center">
  <a href="https://github.com/Thallanar/AuroraGBA/actions/workflows/ci.yml"><img src="https://github.com/Thallanar/AuroraGBA/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20Android-informational" alt="Platforms: Linux, Windows, Android">
  <img src="https://img.shields.io/badge/status-beta-orange" alt="Status: beta">
</p>

<p align="center">
  🇧🇷 <a href="README.pt-BR.md">Leia em português</a>
</p>

---

AuroraGBA is a from-scratch GBA emulator: the ARM7TDMI CPU, graphics, sound,
DMA, timers and cartridge hardware are all implemented in this repository, with
no emulation libraries underneath. On top of the core sits the feature that
started the project: a **Shiny Hunter** that plays the Gen 3 Pokémon games for
you, resetting and re-rolling encounters until it finds a shiny, by reading the
game's RAM directly.

> **Status: beta.** The emulator plays the games it has been tested with from
> start to finish. Beta builds for Windows, Linux and Android are on the
> [Releases page](https://github.com/Thallanar/AuroraGBA/releases), or you can
> [build from source](#building). The development roadmap lives in
> [`ROADMAP.md`](ROADMAP.md) and known bugs in [`BUGS.md`](BUGS.md); both are
> written in Portuguese.

## Screenshots

<p align="center">
  <img src="docs/screenshots/library.png" alt="ROM library with box art" width="100%">
</p>

<table>
  <tr>
    <td><img src="docs/screenshots/golden-sun.png" alt="Golden Sun running"></td>
    <td><img src="docs/screenshots/kirby.png" alt="Kirby & The Amazing Mirror title screen"></td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/emerald.png" alt="Pokémon Emerald title screen"></td>
    <td><img src="docs/screenshots/hunter-panel.png" alt="Shiny Hunter panel next to the game"></td>
  </tr>
</table>

## Features

### Emulation core
- **ARM7TDMI CPU** — full ARM and THUMB instruction sets, register banking,
  interrupts, and real instruction timing (per-region wait states from
  `WAITCNT`, sequential vs. non-sequential access, cartridge prefetch buffer,
  pipeline refill on branches).
- **PPU** — all video modes (tiled 0–2, bitmap 3–5), affine backgrounds and
  sprites, windows, alpha blending and brightness, mosaic.
- **APU** — the four PSG channels plus Direct Sound (FIFO A/B fed by timers and
  DMA).
- **DMA, timers, IRQs, keypad, RTC** (the S-3511A clock used by Pokémon
  Ruby/Sapphire/Emerald).
- **Saves** — SRAM, Flash 64K/128K and EEPROM, persisted as standard `.sav`
  files, plus **save states**.
- **HLE BIOS** — no official BIOS file is needed; BIOS calls (SWI) and the IRQ
  handler are emulated.

### Desktop (Linux · Windows)
- ROM **library** with box art (fetched from libretro's thumbnail database,
  falling back to an in-game screenshot).
- Save states (8 slots), **fast-forward**, **rewind**, screenshots.
- Remappable keyboard and **gamepad** controls.
- Frame pacing driven by the monitor's refresh rate, with dynamic audio rate
  control, so frames stay evenly spaced on 60, 120 or 144 Hz displays.
- Interface in English, Portuguese and Spanish.

### Android
- Native Kotlin app on top of the same Rust core (via JNI), OpenGL ES rendering.
- On-screen touch controls with a layout editor, plus physical gamepads.
- ROM library, `.sav` files and save states stored in a folder you choose.
- Fast-forward (2×/4×/8×), screenshots, and the Shiny Hunter in portrait mode.

### Shiny Hunter
Automates shiny hunting in the five Gen 3 Pokémon games by reading and
decrypting the party/enemy data straight from RAM — no screen scraping.

- **Starters** (Hoenn and Kanto), choosing the target starter automatically.
- **Wild encounters** — triggers and flees encounters on its own, without
  resetting.
- **Gifts** (e.g. Beldum, the Johto starters, Lapras, Eevee) and **static
  legendaries**, including Groudon/Kyogre, which start the battle when you walk
  up to them.
- **Game Corner prizes** in FireRed.
- Re-seeds the game's RNG on every reset, so each attempt is a fresh roll
  instead of a repeat of the same boot timing.
- Shows the target's normal and shiny sprites, taken from the ROM itself.

<table>
  <tr>
    <td align="center"><img src="docs/screenshots/hunter-starters.gif" alt="Shiny Hunter resetting for a starter in Pokémon Emerald"><br><sub>Soft-resetting for a Hoenn starter</sub></td>
    <td align="center"><img src="docs/screenshots/hunter-wild.gif" alt="Shiny Hunter running from wild encounters"><br><sub>Wild encounters, fleeing each one</sub></td>
  </tr>
</table>

### Video filters
- Integer scaling and aspect-ratio lock.
- Shaders (scanlines, LCD grid, LCD3x, CRT, blur) and **custom `.frag`
  shaders**, with a multi-pass pipeline (`.mpass`) that runs **ScaleFX**.
- Pixel-art upscalers: **HQ2x/3x/4x** and **xBRZ 2x/3x/4x**.

### Link cable
- Emulated serial port with a lockstep protocol over TCP — **Gen 3 trades work**
  between two instances.
- Partner discovery on the local network (UDP broadcast + mDNS), on desktop and
  Android.

## Accuracy & performance

The CPU and memory bus are checked against
[jsmolka's gba-tests](https://github.com/jsmolka/gba-tests):

| Test ROM     | What it covers                                   | Result              |
| ------------ | ------------------------------------------------ | ------------------- |
| `arm.gba`    | ARM instruction set (ALU, multiply, LDM/STM, SWP…) | ✅ All tests passed |
| `thumb.gba`  | THUMB instruction set                            | ✅ All tests passed |
| `memory.gba` | Memory regions, mirroring, access widths         | ✅ All tests passed |

To run them yourself:

```bash
./scripts/fetch-test-roms.sh     # downloads the test ROMs into test-roms/
cargo run --release --bin smoke -- test-roms/arm.gba 2000000
# AURORA_DUMP=frame.ppm saves the final screen
```

**Performance.** The core is a pure interpreter (decode cache, specialized
handlers, event-driven timers/audio and tile-based rendering). Headless on an
Intel i5-12400, Pokémon Emerald runs at about **650 fps — roughly 11× real
time**. Audio and video output were kept bit-identical across these
optimizations, verified by hashing them against the previous build.

## Compatibility

Tested by the author, end to end:

| Game              | Plays | Shiny Hunter                              |
| ----------------- | :---: | ----------------------------------------- |
| Pokémon Emerald   | ✅    | ✅ validated in-game                       |
| Pokémon Ruby      | ✅    | ✅ validated in-game                       |
| Pokémon Sapphire  | ✅    | ✅ validated in-game                       |
| Pokémon FireRed   | ✅    | ✅ validated in-game                       |
| Pokémon LeafGreen | —     | 🟡 profiles written, not validated in-game |

Other games are expected to work, since nothing in the core is game-specific,
but they have not been tested systematically. Fishing hunts have only been
validated in Emerald, and Day Care egg hunts are Emerald-only for now.

## Architecture

The project is a Cargo workspace. Everything that touches emulation lives in
`core`; the frontends only draw frames, play audio and forward input.

```mermaid
flowchart TD
    core["<b>core</b><br/>CPU · PPU · APU · DMA · timers<br/>bus · cartridge · saves · RTC · SIO"]
    shiny["<b>shiny</b><br/>Shiny Hunter: game profiles,<br/>Gen 3 data decryption, hunt loop"]
    link["<b>link</b><br/>link cable protocol<br/>(transport-agnostic)"]
    scale["<b>scale</b><br/>HQx / xBRZ upscalers"]
    desktop["<b>desktop</b><br/>egui · cpal · gilrs"]
    android["<b>android</b><br/>JNI bindings"]
    app["Android app<br/>Kotlin · OpenGL ES"]

    core --> shiny
    core --> link
    core --> desktop
    core --> android
    shiny --> desktop
    shiny --> android
    link --> desktop
    link --> android
    scale --> desktop
    scale --> android
    android --> app
```

| Crate | Path | Role |
| --- | --- | --- |
| `auroragba-core` | [`crates/core`](crates/core) | The emulator itself. No UI, no I/O dependencies. |
| `auroragba-shiny` | [`crates/shiny`](crates/shiny) | Data-driven game profiles (RAM addresses, hunt methods), Pokémon data decryption, the reset/encounter loop. |
| `auroragba-link` | [`crates/link`](crates/link) | Link cable state machine and lockstep sync, independent of the transport. |
| `auroragba-scale` | [`crates/scale`](crates/scale) | Pixel-art upscaling filters. |
| `auroragba-desktop` | [`crates/desktop`](crates/desktop) | Desktop app (`auroragba` binary) and the headless `smoke` tool. |
| `auroragba-android` | [`crates/android`](crates/android) | `cdylib` exposing the core to the Kotlin app in [`android/`](android). |

## Building

You need the current **stable** Rust toolchain ([rustup](https://rustup.rs/)).

### Linux

```bash
# system dependencies (Debian/Ubuntu)
sudo apt install libgtk-3-dev libxkbcommon-dev libwayland-dev libasound2-dev libudev-dev

cargo build --release -p auroragba-desktop
./target/release/auroragba

# optional: add a launcher entry to your desktop menu
./scripts/install_linux_desktop.sh
```

### Windows

Build natively with the MSVC toolchain:

```bash
cargo build --release -p auroragba-desktop
```

Or cross-compile from Linux with MinGW (`x86_64-w64-mingw32-gcc`); the flags in
[`.cargo/config.toml`](.cargo/config.toml) link the C++ runtime statically so the
`.exe` runs without extra DLLs:

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release -p auroragba-desktop --target x86_64-pc-windows-gnu
# → target/x86_64-pc-windows-gnu/release/auroragba.exe
```

### Android

Requires the Android SDK (platform 34), NDK 27, **JDK 17** and
[`cargo-ndk`](https://github.com/bbqsrc/cargo-ndk).

```bash
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
export ANDROID_NDK_HOME=~/Android/Sdk/ndk/27.3.13750724

# 1. native library
cargo ndk -t arm64-v8a -t x86_64 -o android/app/src/main/jniLibs \
  build -p auroragba-android --release

# 2. APK
cd android
echo "sdk.dir=$HOME/Android/Sdk" > local.properties
JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64 ./gradlew assembleDebug
# → android/app/build/outputs/apk/debug/app-debug.apk
```

### Tests and lints

```bash
cargo test --workspace --exclude auroragba-android
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

CI runs formatting, Clippy, tests on Linux and Windows, and the Android native
build on every push.

## Legal

- **BIOS:** not included and not required — AuroraGBA boots games with its own
  high-level BIOS emulation.
- **ROMs:** no games are included. Only play ROMs dumped from cartridges you
  own.
- AuroraGBA is an independent project and is **not affiliated with, endorsed
  by, or sponsored by Nintendo, Game Freak or The Pokémon Company**. Game
  Boy Advance and Pokémon are trademarks of their respective owners.

## License

[GPL-3.0-or-later](LICENSE).
