<p align="center">
  <img src="docs/images/auroragba-logo.png" alt="Logo do AuroraGBA" width="320">
</p>

<p align="center">
  <b>Emulador de Game Boy Advance escrito em Rust, com modo Shiny Hunter embutido.</b><br>
  Desktop (Linux · Windows) e Android, compartilhando o mesmo núcleo de emulação.
</p>

<p align="center">
  <a href="https://github.com/Thallanar/AuroraGBA/actions/workflows/ci.yml"><img src="https://github.com/Thallanar/AuroraGBA/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="Licença: GPL-3.0-or-later"></a>
  <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20Android-informational" alt="Plataformas: Linux, Windows, Android">
  <img src="https://img.shields.io/badge/status-beta-orange" alt="Status: beta">
</p>

<p align="center">
  🇺🇸 <a href="README.md">Read in English</a>
</p>

---

O AuroraGBA é um emulador de GBA feito do zero: a CPU ARM7TDMI, vídeo, som,
DMA, timers e o hardware do cartucho estão todos implementados neste
repositório, sem bibliotecas de emulação por baixo. Em cima do núcleo fica a
funcionalidade que deu origem ao projeto: um **Shiny Hunter** que joga os
Pokémon da Gen 3 por você, resetando e re-rolando encontros até achar um shiny,
lendo a RAM do jogo diretamente.

> **Status: beta.** O emulador roda do início ao fim os jogos com que foi
> testado. Builds beta para Windows, Linux e Android estão na
> [página de Releases](https://github.com/Thallanar/AuroraGBA/releases), ou
> [compile a partir do código](#compilação). O roadmap de desenvolvimento está em
> [`ROADMAP.md`](ROADMAP.md) e os bugs conhecidos em [`BUGS.md`](BUGS.md).

## Capturas de tela

<p align="center">
  <img src="docs/screenshots/library.png" alt="Biblioteca de ROMs com capas" width="100%">
</p>

<table>
  <tr>
    <td><img src="docs/screenshots/golden-sun.png" alt="Golden Sun rodando"></td>
    <td><img src="docs/screenshots/kirby.png" alt="Tela de título de Kirby & The Amazing Mirror"></td>
  </tr>
  <tr>
    <td><img src="docs/screenshots/emerald.png" alt="Tela de título de Pokémon Emerald"></td>
    <td><img src="docs/screenshots/hunter-panel.png" alt="Painel do Shiny Hunter ao lado do jogo"></td>
  </tr>
</table>

## Funcionalidades

### Núcleo de emulação
- **CPU ARM7TDMI** — conjuntos de instruções ARM e THUMB completos, banking de
  registradores, interrupções e timing real das instruções (wait states por
  região via `WAITCNT`, acesso sequencial × não-sequencial, buffer de prefetch
  do cartucho, recarga do pipeline nos desvios).
- **PPU** — todos os modos de vídeo (tiles 0–2, bitmap 3–5), BGs e sprites
  afins, janelas, alpha blending e brilho, mosaic.
- **APU** — os quatro canais PSG mais o Direct Sound (FIFOs A/B alimentadas por
  timers e DMA).
- **DMA, timers, IRQs, teclado, RTC** (o relógio S-3511A usado por Pokémon
  Ruby/Sapphire/Emerald).
- **Saves** — SRAM, Flash 64K/128K e EEPROM, gravados como `.sav` padrão, além
  de **save states**.
- **BIOS HLE** — não precisa do arquivo de BIOS oficial; as chamadas de BIOS
  (SWI) e o tratador de IRQ são emulados.

### Desktop (Linux · Windows)
- **Biblioteca** de ROMs com capas (baixadas da base de thumbnails do libretro,
  com fallback para uma captura do jogo).
- Save states (8 slots), **fast-forward**, **rewind**, screenshots.
- Teclado e **gamepad** remapeáveis.
- Ritmo de frames guiado pela taxa de atualização do monitor, com controle
  dinâmico da taxa de áudio, mantendo os frames espaçados por igual em
  monitores de 60, 120 ou 144 Hz.
- Interface em inglês, português e espanhol.

### Android
- App nativo em Kotlin sobre o mesmo núcleo Rust (via JNI), renderizando com
  OpenGL ES.
- Controles touch na tela com editor de layout, além de gamepads físicos.
- Biblioteca de ROMs, arquivos `.sav` e save states numa pasta à sua escolha.
- Fast-forward (2×/4×/8×), screenshots e o Shiny Hunter em modo retrato.

### Shiny Hunter
Automatiza a caça a shinies nos cinco Pokémon da Gen 3, lendo e
descriptografando os dados do time e do oponente direto da RAM — sem analisar a
imagem da tela.

- **Iniciais** (Hoenn e Kanto), escolhendo o inicial-alvo automaticamente.
- **Encontros selvagens** — provoca e foge dos encontros sozinho, sem resetar.
- **Presentes** (ex.: Beldum, iniciais de Johto, Lapras, Eevee) e **lendários
  estáticos**, incluindo Groudon/Kyogre, que iniciam a batalha quando você se
  aproxima.
- **Prêmios do cassino** no FireRed.
- Re-semeia o RNG do jogo a cada reset, então cada tentativa é um sorteio novo
  em vez de repetir o mesmo timing de boot.
- Mostra os sprites normal e shiny do alvo, extraídos da própria ROM.

<table>
  <tr>
    <td align="center"><img src="docs/screenshots/hunter-starters.gif" alt="Shiny Hunter resetando por um inicial no Pokémon Emerald"><br><sub>Soft reset por um inicial de Hoenn</sub></td>
    <td align="center"><img src="docs/screenshots/hunter-wild.gif" alt="Shiny Hunter fugindo de encontros selvagens"><br><sub>Encontros selvagens, fugindo de cada um</sub></td>
  </tr>
</table>

### Filtros de vídeo
- Escala inteira e trava de proporção.
- Shaders (scanlines, grade de LCD, LCD3x, CRT, blur) e **shaders `.frag`
  personalizados**, com pipeline multipass (`.mpass`) que roda o **ScaleFX**.
- Upscalers de pixel art: **HQ2x/3x/4x** e **xBRZ 2x/3x/4x**.

### Cabo de link
- Porta serial emulada com protocolo lockstep sobre TCP — **trocas da Gen 3
  funcionam** entre duas instâncias.
- Descoberta de parceiros na rede local (UDP broadcast + mDNS), no desktop e no
  Android.

## Precisão e desempenho

A CPU e o barramento de memória são verificados com as
[gba-tests do jsmolka](https://github.com/jsmolka/gba-tests):

| ROM de teste | O que cobre                                          | Resultado           |
| ------------ | ---------------------------------------------------- | ------------------- |
| `arm.gba`    | Instruções ARM (ALU, multiplicação, LDM/STM, SWP…)   | ✅ All tests passed |
| `thumb.gba`  | Instruções THUMB                                     | ✅ All tests passed |
| `memory.gba` | Regiões de memória, espelhamento, larguras de acesso | ✅ All tests passed |

Para rodar você mesmo:

```bash
./scripts/fetch-test-roms.sh     # baixa as ROMs de teste em test-roms/
cargo run --release --bin smoke -- test-roms/arm.gba 2000000
# AURORA_DUMP=frame.ppm salva a tela final
```

**Desempenho.** O núcleo é um interpretador puro (cache de decode, handlers
especializados, timers/áudio por evento e renderização tile a tile). Sem
interface, num Intel i5-12400, o Pokémon Emerald roda a cerca de **650 fps —
umas 11× a velocidade real**. A saída de áudio e vídeo continuou idêntica bit a
bit ao longo dessas otimizações, conferida por hash contra a versão anterior.

## Compatibilidade

Testado pelo autor, de ponta a ponta:

| Jogo              | Roda | Shiny Hunter                              |
| ----------------- | :--: | ----------------------------------------- |
| Pokémon Emerald   | ✅   | ✅ validado em jogo                        |
| Pokémon Ruby      | ✅   | ✅ validado em jogo                        |
| Pokémon Sapphire  | ✅   | ✅ validado em jogo                        |
| Pokémon FireRed   | ✅   | ✅ validado em jogo                        |
| Pokémon LeafGreen | —    | 🟡 perfis escritos, ainda não validados    |

Outros jogos devem funcionar, já que nada no núcleo é específico de um jogo,
mas não foram testados sistematicamente. A caça por pesca só foi validada no
Emerald, e a de ovo da creche por enquanto existe só nele.

## Arquitetura

O projeto é um workspace Cargo. Tudo que é emulação vive no `core`; os
frontends só desenham os frames, tocam o áudio e repassam a entrada.

```mermaid
flowchart TD
    core["<b>core</b><br/>CPU · PPU · APU · DMA · timers<br/>barramento · cartucho · saves · RTC · SIO"]
    shiny["<b>shiny</b><br/>Shiny Hunter: perfis dos jogos,<br/>descriptografia Gen 3, loop de caça"]
    link["<b>link</b><br/>protocolo do cabo de link<br/>(independente do transporte)"]
    scale["<b>scale</b><br/>upscalers HQx / xBRZ"]
    desktop["<b>desktop</b><br/>egui · cpal · gilrs"]
    android["<b>android</b><br/>bindings JNI"]
    app["App Android<br/>Kotlin · OpenGL ES"]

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

| Crate | Caminho | Papel |
| --- | --- | --- |
| `auroragba-core` | [`crates/core`](crates/core) | O emulador em si. Sem UI e sem dependências de I/O. |
| `auroragba-shiny` | [`crates/shiny`](crates/shiny) | Perfis dos jogos orientados a dados (endereços de RAM, métodos de caça), descriptografia dos dados de Pokémon, loop de reset/encontro. |
| `auroragba-link` | [`crates/link`](crates/link) | Máquina de estados do cabo de link e sincronização lockstep, independente do transporte. |
| `auroragba-scale` | [`crates/scale`](crates/scale) | Filtros de upscale de pixel art. |
| `auroragba-desktop` | [`crates/desktop`](crates/desktop) | App desktop (binário `auroragba`) e a ferramenta headless `smoke`. |
| `auroragba-android` | [`crates/android`](crates/android) | `cdylib` que expõe o núcleo ao app Kotlin em [`android/`](android). |

## Compilação

É preciso o toolchain **stable** atual do Rust ([rustup](https://rustup.rs/)).

### Linux

```bash
# dependências de sistema (Debian/Ubuntu)
sudo apt install libgtk-3-dev libxkbcommon-dev libwayland-dev libasound2-dev libudev-dev

cargo build --release -p auroragba-desktop
./target/release/auroragba

# opcional: adiciona um atalho no menu do sistema
./scripts/install_linux_desktop.sh
```

### Windows

Compile nativamente com o toolchain MSVC:

```bash
cargo build --release -p auroragba-desktop
```

Ou faça cross-compile a partir do Linux com MinGW (`x86_64-w64-mingw32-gcc`); as
flags em [`.cargo/config.toml`](.cargo/config.toml) linkam o runtime C++
estaticamente, para o `.exe` rodar sem DLLs extras:

```bash
rustup target add x86_64-pc-windows-gnu
cargo build --release -p auroragba-desktop --target x86_64-pc-windows-gnu
# → target/x86_64-pc-windows-gnu/release/auroragba.exe
```

### Android

Requer o Android SDK (platform 34), NDK 27, **JDK 17** e o
[`cargo-ndk`](https://github.com/bbqsrc/cargo-ndk).

```bash
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk --locked
export ANDROID_NDK_HOME=~/Android/Sdk/ndk/27.3.13750724

# 1. biblioteca nativa
cargo ndk -t arm64-v8a -t x86_64 -o android/app/src/main/jniLibs \
  build -p auroragba-android --release

# 2. APK
cd android
echo "sdk.dir=$HOME/Android/Sdk" > local.properties
JAVA_HOME=/usr/lib/jvm/java-17-openjdk-amd64 ./gradlew assembleDebug
# → android/app/build/outputs/apk/debug/app-debug.apk
```

### Testes e lints

```bash
cargo test --workspace --exclude auroragba-android
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

O CI roda formatação, Clippy, testes no Linux e no Windows, e o build nativo do
Android a cada push.

## Aviso legal

- **BIOS:** não incluída e não necessária — o AuroraGBA inicia os jogos com sua
  própria emulação de alto nível da BIOS.
- **ROMs:** nenhum jogo é incluído. Jogue apenas ROMs extraídas de cartuchos
  que você possui.
- O AuroraGBA é um projeto independente e **não é afiliado, endossado nem
  patrocinado pela Nintendo, Game Freak ou The Pokémon Company**. Game Boy
  Advance e Pokémon são marcas de seus respectivos donos.

## Licença

[GPL-3.0-or-later](LICENSE).
