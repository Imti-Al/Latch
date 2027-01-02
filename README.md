# Latch

A lightweight game recorder for Windows, and an alternative to ShadowPlay, Medal and OBS. It takes the parts I like from each
and puts them in one app. Made for myself and friends, but anyone who's interested is welcome to use it.

Replay buffer, keeps the last couple of minutes of your game in memory so you can save them after something happens, and it can record
whole sessions too.

It's an early version. It works, but expect rough edges.

## Install

Get the installer from [Releases](https://github.com/Imti-Al/Latch/releases) and run it. It isn't signed, so Windows SmartScreen will
warn you: choose **More info**, then **Run anyway**.

When there's a new version, Latch tells you in the app and can install it for you. You can turn the check off in **Settings > General**.

## What it does

- **Instant replay:** the last 2 minutes by default, held in memory and only written to disk when you save.
- **Recording**, with the option to include what the replay buffer already holds.
- **Formats:** H.264, HEVC or AV1, encoded on the graphics card, with optional HDR files.
- **Separate audio tracks** for the game and the microphone, with push to talk.
- **Library and editor:** cut a recording into parts, set sound levels, and export an MP4 to a size limit such as 10 MB.
- **Sharing:** drag clips into any chat, copy and paste them, or send them to a Discord channel through a webhook.
- **Source switch:** go from the game to your display or another window and back, in the same recording.
- **Per-game settings, automatic capture and screenshots.**
- **Performance monitor:** FPS, 1% lows, CPU, GPU, memory and DLSS details over your game, as a bar or a panel. Off by default.
- **Tray popup, in-game sidebar and notifications**, all optional.

No account and no telemetry. Clips are only sent anywhere when you share them.

## Performance

How much each recorder slowed the game down, compared with no recorder running:

| Recorder | Average FPS | 1% lows | CPU use (of one core) |
|---|---|---|---|
| Latch | -3.1% | -2.8% | 12% |
| OBS 33.0.1 | -4.7% | -2.9% | 20% |
| ShadowPlay* | -4.5% | -2.3% | not measured |

The FPS differences are within normal variation between runs, so in practice all three cost about the same.

- **PC:** Ryzen 7 5700X3D, RTX 5080, 32 GB RAM, Windows 11 Pro
- **Test:** Valheim (D3D11) at about 100 FPS, capturing 4K at 60 FPS in H.264 at 20 Mbps with a 2-minute replay buffer. Three
  45-second runs each, on 26 December 2026. One freak stutter in a run without a recorder was left out.

\* Tested in a separate session, because it needs the NVIDIA overlay. It's compared with that session's own runs with only the
overlay on.

It's one game on one PC, so your results will vary.

## Requirements

- 64-bit Windows 10 or 11
- An NVIDIA graphics card. AMD and Intel encoders aren't supported.
- AV1 needs an RTX 40 or newer
- Driver 570 or newer to export MP4s with a size limit or a smaller picture

So far it has mostly been tested on Windows 11 with an RTX 5080.

## Using it

Latch has two parts: an engine that captures in the background, with an icon in the tray, and the app for your library and
settings. Closing the app doesn't stop capturing. To stop everything, choose **Exit Latch** in the tray menu.

| Shortcut | Action |
|---|---|
| Alt+Shift+F10 | Instant replay on or off |
| Alt+F10 | Save the replay |
| Alt+F9 | Start or stop recording |
| Alt+F1 | Screenshot |
| Alt+R | Performance monitor: bar, panel or off |
| Alt+Z | Sidebar over the game, once turned on in the settings |

These are ShadowPlay's keys, so they clash if the NVIDIA overlay is on. Latch tells you which ones are taken, and
**Settings > Shortcuts** has a Ctrl+Alt preset that avoids it. You can also set your own.

Replay starts by itself when a game starts. The microphone is off until you turn it on.
Files go to `Videos\Latch`.

## Anti-cheat

For most games Latch loads a small DLL into the game to copy frames, like OBS's game capture. It checks for known anti-cheat
software first, and uses Windows' own screen capture for those games instead. That check can't know every game, so if you're
unsure about one, set the capture source to **Display**, which never touches the game.

The advanced settings have an option to use the game hook despite anti-cheat. It's off by default, has to be turned on for each game
as well, and is at your own risk: it can get you banned.

## Building

You need Visual Studio Build Tools (C++ x64) and a Windows SDK. The rest goes into the project folder and nothing is
installed globally.

1. Rust, using [rustup-init.exe](https://win.rustup.rs/x86_64) in the project folder:
   ```powershell
   $env:RUSTUP_HOME = "$PWD\.tooling\rustup"; $env:CARGO_HOME = "$PWD\.tooling\cargo"
   .\rustup-init.exe -y --no-modify-path --profile minimal -c rustfmt
   ```
2. [FFmpeg 7.1.1 full shared](https://github.com/GyanD/codexffmpeg/releases/download/7.1.1/ffmpeg-7.1.1-full_build-shared.7z),
   extracted so that `third_party\ffmpeg` contains `bin`, `include` and `lib`.
3. libclang from [LLVM 23.1.6](https://github.com/llvm/llvm-project/releases/tag/llvmorg-23.1.6): copy `bin\libclang.dll` and
   `lib\clang` to the same paths in `.tooling\llvm`.
4. Build and test:
   ```powershell
   . tools\env.ps1
   cargo test --workspace
   ```

`tools\package.ps1` builds a folder you can run (`dist\Latch`), and `tools\installer.ps1` builds the installer.
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how it all works.

## Licence

[GPL-3.0](LICENSE). Third-party work is listed in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).
