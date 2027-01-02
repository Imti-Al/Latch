# Latch architecture and decisions

What is built, how it works and why.

Latch is a lightweight, NVIDIA-first Windows game recorder: Instant Replay (RAM ring buffer) plus continuous
recording. Rust and native Windows APIs only: no Tauri/Electron/browser UI, **no AI features, models, APIs or
telemetry in the shipped product** (AI is a development tool only).

## 1. Shape of the system

Two independent halves; the engine never depends on any UI.

| Part | Crate / binary | Role |
|---|---|---|
| Engine | `latch-engine` (`latch-engine.exe`) | Background process. Owns capture, GPU, NVENC, audio, replay buffer, recording, config, hotkeys, tray icon, state. Keeps running when every UI is closed. |
| Hook | `latch-hook` (`latch_hook.dll`) | x64 DLL injected into a game; D3D11, D3D12 (11On12) and OpenGL (interop) capture publishing into shared keyed-mutex slots (`producer.rs`); frame times and drawing for the performance monitor (s10). Test apps `dx11_target`, `dx12_target`, `gl_target`. |
| Vulkan layer | `latch-vk-layer` (`latch_vk_layer.dll` + json) | Opt-in implicit Vulkan layer publishing into the same slots; frame times and drawing for the monitor (s10). Test app `vk_target`. |
| Shared | `latch-shared` | Config types, IPC protocol (control + events), pipe clients (`request`, `subscribe`), injection policy lists (`policy.rs`), settings/target view logic shared by the sidebar and the app (`view.rs`). No Windows-API or FFmpeg dependency, so UIs stay small. |
| Tray popup | `latch-popup` (`latch-popup.exe`) | Slint popup opened from the tray icon. Pure IPC client. |
| Quick Controls | `latch-ui` (`latch-ui.exe`) | Slint window. **Prototype, tested and working, frozen**: not polished or extended. |
| In-game sidebar | `latch-overlay` (`latch-overlay.exe`) | Slint sidebar spawned by the engine on its hotkey (opt-in). Pure IPC client. |
| App | `latch-app` (`latch.exe`) | Slint window: library, player with trimming and MP4 export, settings. IPC client; reads, trims and exports finished files itself; one instance. |

Rules that hold for every control surface (hotkeys, tray, popup, CLI, future app/overlay):
- Everything goes through the engine's named pipe. The engine is the single source of truth for state.
- Closing/reopening a UI never restarts capture, interrupts recording or resets the replay buffer.
- No UI polls or renders while it is not visible (the popup is a process that exits on close).

Build/tooling: Rust in `.tooling`, FFmpeg 7.1.1 shared in `third_party\ffmpeg`, libclang in `.tooling\llvm\bin`.
`. tools\env.ps1` sets the environment (including `BINDGEN_EXTRA_CLANG_ARGS`, needed when the newest
Windows SDK lacks ucrt). **Any script that runs a debug binary must dot-source `env.ps1` first or the FFmpeg DLLs
are not found (exit `0xC0000135`).** `tools\package.ps1` builds `dist\Latch` (engine, app, popup, overlay, ui, hook DLL, Vulkan layer + json, FFmpeg DLLs;
test apps stay in `target\release`).

## 2. Capture

### Backends
- **D3D11 hook (preferred for games).** The DLL hooks `Present`/`Present1`, copies the back buffer into a two-slot
  keyed-mutex shared texture ring; the engine consumes the ring. Only the copy runs before the original `Present`; right
  after it the hook releases that slot, acquires the other one in advance, `Flush`es and publishes, because each mutex
  call submits whatever the game has recorded and would split its frame. Handles resize, MSAA resolve, sRGB
  mapping, engine restart and re-arm while the DLL is still loaded (the DLL cannot be rebuilt while a game holds
  it; restart the game). Per-process shared names `Local\LatchCapture-{pid}`. The cost of the
  fence and handoff itself is within measurement noise.
- **D3D12 (2026-12-22, same DLL, `latch-hook/src/d3d12_hook.rs`):** the Present detour tries the D3D11 back buffer
  first; if the swapchain's device is an `ID3D12Device`, an `ExecuteCommandLists` detour has recorded the last DIRECT
  queue, a D3D11On12 device wraps the current back buffer, and `AcquireWrappedResources -> CopyResource -> Release ->
  ReleaseSync(READY) -> Flush` feeds the unchanged two-slot keyed-mutex ring (engine side unchanged; status label
  `d3d12-hook`, read from the hook's last build step; OpenGL is still called `d3d11-hook`). `ResizeBuffers(1)` drops wrapped resources first; FP16 (HDR) back buffers are delivered as they are (HDR: s3); other DXGI users fault with
  `E_NOINTERFACE` -> immediate WGC. Vtable discovery and queue detour adapted from veeenu/hudhook (MIT, notice in the
  file); design after OBS `d3d12-capture.cpp`. Script-tested with `dx12_target` (incl. resize); **no real D3D12 game
  yet**; multi-queue games (queue choice), frame-generation/proxy swapchains, device removal untested.
- **Vulkan (2026-12-22, opt-in `vulkan_layer`, default false):** implicit layer `VK_LAYER_LATCH_capture`
  (`crates/latch-vk-layer`, `latch_vk_layer.dll` + json, uses `ash`). Opt-in because the loader puts an implicit layer
  into every Vulkan process, anti-cheat games included (same unsigned-module risk as injection). The engine registers its
  own `HKCU\Software\Khronos\Vulkan\ImplicitLayers` value at startup only when enabled (removing those of other copies of Latch: the loader takes only the first layer of a
  name) and removes only its own value otherwise; games must be restarted after enabling. The loader ignores `HKCU` for games that run as administrator, and the hook cannot open
  them either: always WGC, and the status says so. The layer is pass-through unless the process passes the shared
  policy (`latch-shared/src/policy.rs`, also used by `hook_policy.rs`; checked anew at every device, swapchain and start of a capture,
  because anti-cheat may load late). **A running game can be captured (2026-12-26):** in an allowed process every
  device gets `VK_KHR_external_memory_win32` + `VK_KHR_win32_keyed_mutex` and every swapchain `TRANSFER_SRC` if the surface
  offers it; if the driver refuses, the call is repeated as the game made it. Nothing else happens until the engine creates
  `Local\LatchVulkanRequest-{pid}` (looked for every 250 ms while the game presents). Then a thread of its own creates the D3D11 device
  on the matching LUID and imports the two keyed-mutex slots (`latch-hook/src/producer.rs`) as `VkImage`s, so the game does not
  stall; each presented image is copied into them. When the request goes, the slots are freed as soon as the fences of their copies have
  signalled (never `vkDeviceWaitIdle` during play: other threads may be submitting); the D3D11 device stays for the next capture.
  Lasting faults are repeated for every request, and the engine ignores faults older than its own. Unsupported cases (Vulkan 1.0,
  missing extensions/format, no TRANSFER_SRC) fault -> WGC within ~1 s. FP16 is taken
  only as scRGB; `A2R10G10B10` is refused (the raw copy would swap red and blue). Engine: layer
  loaded + setting on -> no injection, request + wait; otherwise WGC with a "restart the game" log line. **D3D game
  that also uses Vulkan (2026-12-26):** while every live instance of an allowed process was created without
  `VK_KHR_surface`, so none can present, the layer keeps an event `Local\LatchVulkanOffscreen-{pid}`; with it and a D3D
  module loaded the engine uses the hook, whatever `vulkan_layer` says. The first instance that could present withdraws it for
  good. A missing swapchain is no proof (a starting Vulkan game has none), so a D3D game whose instance has the extension
  still takes the layer path and ends on WGC. Script-tested (`tools\vulkan-check.ps1`, 34 checks, layer loaded via the loader env var
  into `vk_target` only, registry check on a scratch key `LATCH_TEST_VK_KEY`). **Real game (2026-12-26):** Valheim with `-force-vulkan`, in the menu, a world and
  through three changes between window and fullscreen: 60 fps, valid replays; by hand no hitch when arming, saving or recording, 5 % of the FPS lost, as with the D3D11 hook.
- **OpenGL (2026-12-22, same DLL, `latch-hook/src/gl_hook.rs`):** detours `wglSwapBuffers`/`wglSwapLayerBuffers`/gdi32
  `SwapBuffers` (installed only when `opengl32.dll` is loaded; the DLL never imports opengl32). Before each swap it blits
  the back buffer, Y-flipped, through `WGL_NV_DX_interop2` into a private bridge texture on a D3D11 device created in the
  game (adapter matched to `GL_RENDERER`), which is copied into the unchanged keyed-mutex slots. The bridge exists because
  NVIDIA's interop refuses NT-handle keyed-mutex textures (measured): one extra same-GPU copy. GL state touched is saved
  and restored. No interop, GL < 3.0, MSAA default framebuffer or interop failure -> `E_NOINTERFACE` -> WGC in ~0.5 s.
  The producer no longer treats an engine-requested slot rebuild as a fault (no 1 s backoff; arming ~0.7 s). Script-
  tested (`tools\gl-check.ps1`, 29 checks incl. orientation, resize, context recreation, state restore); NVIDIA only,
  **no real OpenGL game yet**; an opengl32 process that never swaps waits out the 5 s attach timeout before WGC.
- **Losing the hook or layer during a capture (2026-12-26, `FaultWatch` in `session/stage.rs`):** a game may change to a
  swapchain, adapter or window whose pictures Latch cannot get directly. Every producer repeats a lasting fault (hook 1/s, layer 4/s);
  new faults at two polls with no frame between them and at least 1 s without a picture hand the session to WGC. The encoder, picture size,
  replay, running recording and audio go on in the same file, about 2 s without pictures. The game's current window is taken, also a new
  one; while it is minimised the switch waits. A game that only pauses (loading) reports no faults and is left alone. An explicit `hook`
  backend never switches; WGC stays until the capture ends or the source is switched (below). `capture_backend` and
  `last_error` say so.
- **WGC (Windows.Graphics.Capture) fallback / non-game targets.** Fixed 60 fps via 1 ms `MinUpdateInterval` and a
  nearest-slot `FramePacer::select_grid`. Used when the hook is rejected or unsuitable and for display capture. It
  follows a window's new size. Windows sends no pictures of a source that stands still: the engine then encodes the last one again once a
  second, and at once when a recording waits for its first picture, and forces a key frame after 2.5 s without one
  (the encoder counts pictures, not time; the replay would otherwise lose its key frames).
- **Auto = injection policy** (`hook_policy.rs`, decided once per arm; reference: OBS game capture). For a window
  target (Fullscreen, Specific window, Foreground) the hook is tried **first at any window size**, as OBS does for its
  specific-window and hotkey modes; WGC is the fallback (OBS has none). The hook is **not** injected when:
  1. the exe is excluded (`EXCLUDED`: OBS's `blacklisted_exes` - explorer, Steam, launchers, Chrome, Firefox, Discord,
     Skype, cmd, shell hosts - plus Edge/other browsers, Electron apps, terminals, video players, OBS, NVIDIA overlay);
  2. anti-cheat is detected (`latch-shared/src/policy.rs`): a protected game by name (`PROTECTED_GAMES`, only those that
     leave no other evidence: Riot, Valve's VAC games, HoYoverse, Fortnite and others), a loaded anti-cheat module, or an
     anti-cheat file or folder (`ANTI_CHEAT_FILES`) in the exe's folder or up to five parents, never at or above a library
     folder, so a neighbouring game does not count. Limits: other VAC games are missed; `hl` and `hl2` also cover the
     single-player games on those engines. These are captured with WGC, which never touches the process, unless the user lifts this rule for the game (next entry);
     unlike OBS, Latch has no anti-cheat-compatibility injection;
  3. the process cannot be opened for inspection (protected or more privileged than the engine);
  4. none of `d3d11.dll`, `d3d12.dll`, `opengl32.dll` is loaded, or the process is Vulkan (layer path, never injected,
     even if it also loads opengl32): WGC starts at once.
  Cost: one `OpenProcess`, one module list (`EnumProcessModulesEx`) and at most six folder listings per arm; nothing runs in
  the background. If a hooked game presents through a swapchain the hook cannot capture, the
  hook records `E_NOINTERFACE` and the engine falls back to WGC on the first such fault instead of the 5 s timeout. A game that has only
  presented nothing by then (still loading) is captured by WGC meanwhile; the hook takes over with its first frame, for up to 5 minutes (`Stage::late`), after the checks were made again. The
  explicit CLI backend `hook` still obeys rules 1-3. Display targets always use WGC. The
  "Fullscreen" target also skips excluded apps when searching (a fullscreen browser is not a game; OBS does the same).
  Before 2026-12-22 the rule was "hook only if the window covers its monitor" (Valheim: hook at 4K, WGC at a 2K window).
  **Validated 2026-12-22.** Real game, packaged build: windowed Valheim at 2560x1440 (window 2582x1496 on the 4K
  monitor, so the old rule would have used WGC) armed with `d3d11-hook` for both the Specific-window and Foreground
  targets, in 1.1-1.2 s, about 60 fps (722-724 frames in 12 s), valid replays (verify-mkv: no decode errors), real game
  image, no fallback or injection errors in the log. Script (`policy-check.ps1`, `dx12_target` test app): D3D12-only
  and D3D12 with d3d11.dll loaded -> hook, frames and a valid replay, re-arm works; D3D12 FP16 -> hook (since
  2026-12-25; before that the prompt WGC fallback). Valheim's
  `-force-d3d12` is not honoured by its Unity build (still D3D11), so no real D3D12 game has been tested. Vulkan and
  OpenGL are script-tested only (above). After a fast fallback `latch_hook.dll` stays in the process
  (it is never unloaded by design) and retries the unsupported swapchain once per backoff interval; negligible.
- **The hook despite anti-cheat (2026-12-29, off by default, at the user's own risk).** Rule 2, and only that one, is lifted for a game while two switches
  are on (`EngineConfig::hooks_despite_anti_cheat`): `allow_hook_with_anti_cheat` (app > Capture > Advanced), which alone changes nothing, and
  `hook_despite_anti_cheat` in the profile of the game (app > Games). Each asks with a warning first, the one of the game with a box to tick, and a game that uses
  it keeps a label. The game's switch can only be turned on once anti-cheat was found in it (`EngineStatus.protected_programs`: at most 20 programs since the engine
  started, with the evidence but no folders). When such a capture is armed, the log and `last_error` name the evidence before anything is injected.
  **Turning either switch off ends the hook's capture at once** (`end_withdrawn_hook`): the recording is saved and a new one started, the replay starts anew, and
  capture goes on with WGC. The DLL stays in the game, idle, until the game ends.
  Nothing is hidden from an anti-cheat or worked around: it is the same direct injection as in any game, and an anti-cheat that blocks it leaves WGC. The
  Vulkan layer decides inside the game, does not know the switches and stays inert there. Script-tested with faked evidence (`policy-check.ps1`); never tried with a protected game.
- **Anti-cheat: no compatibility injection (decided 2026-12-22).** OBS's "Use anti-cheat compatibility hook" (on by
  default) launches `inject-helper64.exe <dll> 1 <game window thread id>`; the helper loads `graphics-hook64.dll`
  into itself and calls `SetWindowsHookEx(WH_GETMESSAGE, dummy_debug_proc, dll, thread)`, so Windows loads the DLL
  into the game when that thread next takes a message; the helper then posts `WM_USER+432` and the DLL unhooks itself.
  No handle to the game, no remote thread, no remote memory write (the direct path uses `OpenProcess(PROCESS_ALL_ACCESS)`
  + `CreateRemoteThread(LoadLibraryW)`, as Latch does). OBS also obfuscates the API names against signature scanners.
  The method alone is not why OBS works in protected games: its hook DLL is Authenticode-signed and known to the
  anti-cheat vendors. An unsigned `latch_hook.dll` loaded the same way into an Easy Anti-Cheat or BattlEye game would
  be refused or reported, risking kicks or account action, and Vanguard / VAC trusted mode refuse unknown modules
  outright. Ordinary games work with direct injection (Valheim). The path would therefore have no game it could
  safely be used for, so it is not built; protected games use WGC, which never touches the process, by default. Requirements to
  revisit: Authenticode-signed engine, helper and hook DLL (stable, versioned); vendor allow-listing (Epic/EAC,
  BattlEye, Riot, Valve); then the OBS design is directly applicable to Latch (helper exe, exported `WH_GETMESSAGE`
  proc that unhooks itself, DllMain skipping hook installation inside the helper, DLL pinned in the game; shared
  texture and IPC unchanged), enabled per vendor in `hook_policy.rs`. Name obfuscation would not be adopted.
- Known incompatibilities: Unigine Superposition (its D3D11 device refuses shared textures, `E_INVALIDARG`, WGC
  fallback works); 32-bit games (Heaven) are not hooked (x64 DLL only). Never inject into overlay processes.
- **Yellow outline:** WGC window capture draws it (Windows' capture indicator). The engine sets
  `IsBorderRequired = false`, the documented Windows 11 opt-out, and logs `capture outline: opted out` or why Windows
  refused. Nothing else is done to circumvent it. **Validated 2026-12-22**: no border on windowed Valheim (Win 11).
- WinRT: a parked keeper thread holds the multithreaded apartment for the process lifetime. Without it, the last
  session's `RoUninitialize` invalidated windows-rs's cached factories and the **second WGC session crashed the
  engine** (pre-existing bug, fixed this way; keep it).

### Capture targets (`latch-engine/src/targets.rs`)
`capture_target` in config, settable over IPC and persisted. Hotkeys, tray, popup and `StartCapture` without a pid
arm the configured target; an explicit pid still wins. Resolved when arming, not when configured: **a running
capture keeps its target**, a new one applies at the next arm (the popup says so while capturing). Only the source
switch (below) changes what a running capture shows.

| Mode | Behaviour |
|---|---|
| `any_game` (default; shown as **Fullscreen**) | Foreground window if it covers its monitor (within the rule below), else the first window that does (fullscreen or borderless). A smaller windowed game is **not** found by design: the refusal says to use Window or Foreground. Maximised windows with a normal border are not "fullscreen" (OBS's rule; otherwise a maximised app with an auto-hide taskbar qualified). Skips tool / no-activate / click-through windows (NVIDIA, Steam, Game Bar overlays), cloaked and minimised windows, the shell (`explorer`) and Latch. Arms once; it does not wait for a game to appear (OBS does). |
| `window {exe}` | Largest window of that executable (`valheim` or `valheim.exe`), whatever has focus. |
| `foreground` | The application in front when arming (its top-level owner, so a game's dialog resolves to the game). If Latch or the shell is in front (tray popup, taskbar, overflow flyout, desktop, Start, search), the **application the user was last working in** is used: the engine's existing `EVENT_SYSTEM_FOREGROUND` WinEvent hook (one callback per focus change, on the hotkey thread; no polling, no extra thread) records the last window that is not Latch, not shell (File Explorer folders count as applications), not a tool window. Stored with its process id and validated when used: closed or handle-reused -> refusal "has closed"; minimised/hidden -> refusal naming it; none since the engine started -> refusal "no application to capture". Script-tested (`tools\foreground-check.ps1`) and **hand-verified** with the packaged build (2026-12-22): the last focused application is selected; clicking the desktop keeps it (accepted behaviour). |
| `display {index}` | Whole monitor via WGC `CreateForMonitor`; process 0, output folder `Desktop`. shortcut: index changes if monitors are rearranged. |

Latch refuses to capture itself (`latch*` executables, its own pid). `ListCaptureSources` returns monitors and
windows for selectors.

**Source switch (2026-12-27, `SwitchSource`, `source_switch`):** the running capture of a game changes between the game
and one second source: the display the game is on (default), a chosen display or a program's largest window (not of the
game's own process). A capture of a configured display cannot switch. Replay, recording, encoder, picture size and audio
go on in the same file, with increasing timestamps (`session/stage.rs`). The new source takes over with its first picture
and only then the old one stops; naming the source still shown cancels a waiting change. A new source that gives no
picture within 5 s is given up with a notification. Going to the second source releases the game's hook; going back
attaches it again as chosen at the start, with WGC as fallback (after a lost hook only WGC), and waits while the game is
minimised or draws nothing in the background. Each source has its own HDR to SDR conversion into the session's format; other shapes are fitted (s3). Only
asked changes happen by default. `return_with_game` also returns when the game comes to the front, but only after another
application was in front. The game closing ends the capture unless `keep_after_game` and the second source is shown; a
closed second window (about 1 s without pictures) or a disconnected second display returns to the game. After the game has closed, every UI
still names what is captured. The second source and both options apply at once.
Real game (Valheim D3D11, 4K, Windows in HDR, 2026-12-27): two changes each way during a recording, display after 0.1-0.2 s, game after 1.1-1.2 s (the old
source is shown until then); recording and replay valid, largest gap 50 ms, same colours. No cost while the game is shown; the display costs more.
Script: `tools\switch-check.ps1` (all three kinds of second source, both options, closing windows and games). Not tested: a Vulkan game, a minimised real game.
**Automatic capture (2026-12-23, `auto_capture.rs`, on by default since 2026-12-26):** after a foreground change up to five checks (1 to
30 s; a game becomes fullscreen and loads its graphics API late), then nothing: no polling. Arms through the normal
`StartCapture` and injection policy when the application in front covers its monitor, is not excluded or on
`auto_capture_ignore`, and has a graphics API loaded (or cannot be inspected; that gives WGC). With a `window` target only
that program counts, at any size. A process whose capture the user stopped, or that could not be captured, is left alone
until it restarts. Script-tested (`tools\automation-check.ps1`); **no real game yet**.

**Game profiles (2026-12-23, `game_profiles`):** optional overrides per executable (`GameProfile` in `latch-shared/src/profile.rs`):
bitrate, replay length and memory, system audio, microphone and its mode, audio tracks, `capture`, `auto_capture` and `hook_despite_anti_cheat` (above; not optional, `false` by default). A key that is absent
follows the general settings, also when those change later. `session_options` resolves the target first, then applies the
profile of that process (`EngineConfig::for_game`), so every way of arming gets it; as with other capture settings, an edit
applies at the next arm (microphone mode: at once).
- `capture`: absent = choose as usual; `wgc` = never the hook or layer; `display` = the display the game is on, saved
  under the game's name and ended when its window closes. There is no "force the hook": it would only remove the WGC
  fallback. A backend named in `StartCapture` beats the profile.
- `auto_capture`: `true` arms the program at any size even with the general switch off; `false` never. It beats
  `auto_capture_ignore` and a `window` target, being the more specific choice.
- A capture of a configured display (`display {index}`) has no process and therefore no profile.

## 3. Video encoding
Async NVENC (4 frames in flight): H.264, preset P4, LOW_LATENCY tuning, High profile, VBR, 2 s GOP, **no B-frames**.
Bitrate `bitrate_mbps` (default 30 since 2026-12-24, before that 20; a stored value stays). Muxed to MKV.
**Format** (`video_codec`, 2026-12-25): H.264 (default), HEVC Main or AV1 Main, 8-bit, otherwise with the same settings; for all games alike, from the next capture on. A card
that cannot encode it (AV1 needs an RTX 40 or newer) records H.264; the engine logs it and `status.video_codec` names what is really used. FFmpeg's muxer brings HEVC and AV1 into MKV's
form. NVENC puts the AV1 sequence header only into the first picture unless told otherwise (`repeatSeqHdr`), and then a replay from a later key picture cannot be decoded.
Findings (Valheim 4K foliage, moving camera, 20 Mbps): PSNR ~24.8 dB / SSIM ~0.748. Richer NVENC settings (P5/P7, AQ,
lookahead, B-frames) and x264 medium score within ~0.3 dB: the content is **bitrate-limited, not encoder-limited**.
40/60/100/200 Mbps give SSIM 0.82/0.85/0.88/0.92. No encoder change was made.
Colour tags are written by the muxer: BT.709 limited for SDR files (container only; the bitstream has none), BT.2020 PQ for HDR.
Open decision: resolution-dependent default bitrate (suggested 40-50 Mbps at 4K).

### Capture-to-encode pipeline (audited 2026-12-22, again with HDR 2026-12-27, against the code)
One D3D11 device + its immediate context on the NVIDIA adapter per session (`gpu.rs` `D3d11::new_nvidia`, feature level
11.0, BGRA support, no debug/multithread flags). The same device is the WGC frame-pool device, the hook-consumer device,
the video-processor device and the NVENC session device (`NV_ENC_DEVICE_TYPE_DIRECTX`). There is no second device for the pictures that are recorded
(the comparison that tells HDR10 from 10-bit SDR opens one for one picture, "HDR to SDR" below) and no deferred context. Frames and encoding go one at a time through `Mutex<Video>`, from the session thread (hook) or the
WGC `FrameArrived` callback. A source switch (s2) opens the new source on a thread of its own, so `ID3D11Multithread`
protection is switched on from the first one on.

| Stage | Where / API | Copy or conversion | Classification |
|---|---|---|---|
| Game back buffer -> shared slot | game process, hook DLL, game's device/context; 2-slot keyed-mutex ring; copy before `Present`, mutex calls and `Flush` after it | GPU copy (resolve if MSAA, sRGB->UNORM view mapping) | required; **settled** (order since 2026-12-26) |
| Shared slot -> engine-owned BGRA texture | engine, `hook_capture.rs` `CopyResource` while holding the keyed mutex (`AcquireSync` timeout 0), then `ReleaseSync` + `Flush` | GPU copy, same adapter | required by the handoff (frees the game's slot at once); experiment e5 (skip this copy) measured no meaningful gain, **settled** |
| WGC frame | WGC free-threaded frame pool on the session device (2 buffers) | none by Latch: the WGC surface goes straight to conversion; Windows has copied every composed picture into it, also those above 60 a second, which Latch closes unused | the copy is Windows' and costs a little over half of what display capture costs the game; desktop duplication costs more |
| FP16 or HDR10 -> BGRA (only HDR) | `hdr.rs`, one draw into an own BGRA8 texture | one more full-size GPU pass | its cost is not measurable in a game |
| BGRA -> NV12 (+ scale if source size != encoder size) | `convert.rs` `ID3D11VideoProcessor` `VideoProcessorBlt` into the NVENC input slot; input RGB full range, output BT.709 limited | one GPU conversion pass, written directly into the registered NVENC surface | optimal for 8-bit input; views are cached |
| NV12 -> NVENC | 4 NV12 `D3D11_BIND_RENDER_TARGET` textures registered once (`nvEncRegisterResource`), mapped per frame (`nvEncMapInputResource`), unmapped on completion | none (GPU-resident input) | optimal (SDK's recommended externally-allocated-resource path) |
| Bitstream -> CPU | `nvEncLockBitstream` after the completion event, copied into a `Vec` for the replay ring/writer | encoded data only (~40 KB/frame at 20 Mbps) | required |

HDR files use P010 surfaces and two draws of `p010.rs` instead of the video processor. NVENC always gets a converted texture, never the captured one: no CPU readback, but not zero-copy.
Raw pixels reach the CPU only for screenshots and in `hdr.rs` `sample`: 32 rows of a 10-bit hook frame on an HDR display, every 2 s until it is known whether it is HDR10 (a game that stays dark goes on being asked);
its `Map` waits for the graphics card. Never for FP16 or WGC frames that are recorded. (`diag.rs` readbacks are diagnostic, env-gated.) Per-frame `stats::mark`
is a no-op unless `LATCH_STATS` is set.

**NVENC mode (async, per SDK 13.1 section 6.1):** `enableEncodeAsync = 1`; `RING = 4` slots, each = NV12 texture +
registered resource + bitstream buffer + auto-reset event registered with `nvEncRegisterAsyncEvent` and passed as
`NV_ENC_PIC_PARAMS::completionEvent`; unregistered/destroyed in `release_slot`. `nvEncEncodePicture` returns without
waiting. Completion is collected **on the submitting thread**: after each submit, every finished frame is collected in
order (`WaitForSingleObject(event, 0)`), then `nvEncLockBitstream` (doNotWait = 0, but the event has already fired, so
it does not block), copy, unlock, unmap. The thread waits (up to 2 s) only when the slot it needs is still in flight,
i.e. 4 frames behind (66 ms budget at 60 fps). Not a dedicated completion thread, deliberately: SDK section 6.3 warns
that `NvEncLockBitstream` "can internally use the application's DirectX device", and Latch's one immediate context is
busy on the submit thread; a second thread would need `ID3D11Multithread` locking or a second device. Cost of the
current choice: a finished packet is collected at the next submit (<= 1 frame later), and if the source stops sending
frames (static WGC window) up to 3 finished packets wait until the next frame or the session flush.

**Synchronisation and stalls:** the game thread never waits on Latch (producer acquire timeout 0; a busy slot drops the
frame). The engine's only waits are: keyed mutex acquire (timeout 0), the NVENC ring-full wait (on the engine thread or
the WGC callback; never the game), and save/stop flushes. Back-pressure: hook ring full -> producer drops (counted);
NVENC ring full -> engine blocks briefly, hook slots stay Ready, game keeps running; WGC ring full -> WGC drops.
GPU ordering on the single immediate context makes the reused owned texture and NV12 slots hazard-free (copy -> convert
-> encode are queued in order; an NV12 slot is not reused until its frame has completed).

**Differences from OBS (`plugins/obs-nvenc/nvenc.c`, `nvenc-d3d11.c`, obs-rust fork identical in substance):** OBS
encodes **synchronously** (`enableEncodeAsync = 0`, `nvEncLockBitstream` blocking, output delay from a buffer count of
`max(4, ...)`); its encoder owns a **separate D3D11 device** on the render adapter and per frame does keyed-mutex
`AcquireSync(INFINITE)` on the render device's NV12 shared texture + `CopyResource` into a registered NV12 texture
(textures get `SetEvictionPriority(MAXIMUM)`); RGB->NV12 happens earlier in OBS's renderer by shader, after the game
capture has been composited into the scene. Latch has one device, no cross-device NV12 copy and no CPU wait on a keyed
mutex, and is asynchronous. OBS reroutes to its non-texture ("soft", CPU-upload) encoder when the texture path is
unsuitable (different GPU without offload, CPU scaling, non-NV12/P010 output, texture-encoder init failure); Latch's
equivalent fallback is capture-level (hook -> WGC, both GPU-resident on the NVIDIA device; WGC also covers a game
running on another adapter). Latch has no CPU-upload encoder path and does not need one for its inputs.
**Encoder reliability (2026-12-22):** the encoder size comes from `nvEncGetEncodeCaps` WIDTH_MAX/HEIGHT_MAX for the format
on the actual GPU; a larger capture is downscaled by the video processor to the largest even, aspect-preserving size
(logged once; MKV metadata uses the encoder size). The picture size then stays for the whole session: a source of
another shape (source switch, s2, or a game that changes shape) is fitted into it with black bars. Test override `LATCH_TEST_MAX_ENCODE_WIDTH`. NV12 slots and the
hook-owned BGRA texture have `DXGI_RESOURCE_PRIORITY_MAXIMUM`. Video-processor views are cached per texture (4 outputs,
<= 3 inputs; dropped with the converter). Finished NVENC packets are also collected (non-blocking) when no frame arrives:
on a hook `next_frame` timeout (50 ms) and in the WGC 100 ms loop, so an idle source's tail reaches saves/stops.
Script-tested (unit test, e2e, policy-check, forced 320 px cap -> valid 320x180 MKV); no physical >4096 display tested.
References: NVIDIA Video Codec SDK 13.1 NVENC Programming Guide sections 4.1.2 (external resources), 6.1 (async),
6.3 (threading model): https://docs.nvidia.com/video-technologies/video-codec-sdk/13.1/nvenc-video-encoder-api-prog-guide/

### HDR to SDR (`hdr.rs`, 2026-12-25)
Between capture and video processor, `Video::submit` hands every frame to `hdr::Input`. SDR frames pass through; HDR frames
go through one pixel-shader pass into a BGRA8 texture, which the video processor and screenshots then use.
- **Curve:** linear light relative to a reference white; unchanged below a knee, above it compressed so that 1000 nits become
  full white, the same factor for all three channels (hue stays). Games through the hook: white 203 nits, knee 0.5. WGC: white
  = Windows' "SDR content brightness", knee 0.9, because the picture may be an ordinary SDR window (its white becomes about 250).
- **What a frame is:** FP16 is always scRGB (on an SDR display it is only clipped). 10-bit is either HDR10 or plain SDR (Unreal's
  default), and DXGI cannot be asked which. If the display is in HDR, a few rows of the frame are read both ways and the
  brightness distribution is compared with one WGC frame of the window, once per format, size or change of the display; dark frames wait for a
  brighter one. The first frame waits up to 1 s for the answer; until there is one, frames count as SDR.
- **WGC** uses an FP16 pool on an HDR display. WGC captures, and hook captures with FP16 or 10-bit frames, check the
  display every 2 s and follow HDR being switched on or off, another brightness, or the window moving to another display.
- **Cost:** GPU 0.03 ms at 1440p, 0.065 ms at 4K (measured, RTX 5080); nothing for SDR frames. FP16 doubles the size of the hook's copies.
- **Limits:** a game that switches its own HDR while format, size and display stay as they are is noticed after arming again.
  Highlights above 1000 nits clip. `LATCH_TEST_HDR=1` treats every display as HDR and 10-bit as HDR10 (tests).
- The curve and its constants are in `latch-shared/src/tone.rs`; the app shows HDR files with the same ones (s8).

### HDR files (`hdr_recording`, off by default, 2026-12-25)
Instead of mapping to SDR, HDR captures are recorded as HDR10: 10 bits, BT.2020, PQ, limited range, HEVC Main10 or AV1. H.264 has no HDR, so HEVC is taken for it.
- **Decided once per capture,** at the first frame, because encoder, header and replay buffer have one format: display in HDR and frames in FP16 or 10-bit HDR10. A 10-bit
  picture too dark to tell counts as HDR. Everything that follows becomes HDR10, SDR frames with their white at 203 nits. Games with 8-bit or 10-bit SDR frames in the hook stay SDR files.
  Windows' capture gives FP16 for everything on an HDR display, so there SDR games become HDR files too (correct in light, white at Windows' SDR brightness).
- **Passes:** FP16 and SDR frames go through a shader into 10-bit PQ (`hdr.rs`), HDR10 frames need none; `p010.rs` writes the two planes of the encoder's P010 surface with the BT.2020 matrix,
  scaling and left-sited chroma. Within half a code of the exact values; 0.02 ms at 1440p, 0.03 ms at 4K (RTX 5080).
- **Fallback:** a card without a 10-bit encoder for AV1 takes HEVC, without both SDR; the same if setting up HDR fails. `status.hdr` says what is recorded.
- **Metadata:** the MKV names the real display (primaries, brightness; DXGI) as mastering display, P3 with 1000 nits if it does not describe itself. No MaxCLL: it is not measured.
- **Screenshots** stay SDR.

## 4. Replay buffer and recording
- **Replay:** RAM ring of encoded packets bounded by `replay.duration_seconds` (120) and `replay.memory_bytes`
  (1 GiB); admission can be toggled (`SetReplayEnabled`). Saving writes the buffered GOPs to
  `<exe>_<timestamp>_Replay.mkv` on a worker; the buffer keeps filling.
- **Continuous recording:** independent bounded writer with its own forced IDR. Works with or without replay.
- **Pre-roll** (`recording_includes_replay`, default **false**): when true, starting a recording first writes the
  replay buffer, joined exactly (verified by `tools\compare-join.py`). Hotkey/popup request pre-roll; the engine ANDs
  it with the setting (a plain press must not write old footage; this once produced a 1:55 clip).
- **Screenshots** (`screenshot.rs`): `TakeScreenshot` answers at once, the result is a notification. While capturing, the
  next frame is read back once on the engine's capture thread; without a capture (or if nothing draws for 1 s) WGC
  delivers one frame of the chosen display or the window in front. PNG through WIC, next to the recordings. HDR is mapped
  to SDR as in recordings.
- **Storage limit** (`storage.rs`, `storage_limit_gb`, 0 = off, else >= 5): after each finished save the oldest recordings
  are deleted permanently until the rest fits. Only `.mkv` files that still have the name Latch gave them count or are
  touched; never the file just saved, files in use, favourites, recordings with a project (both s8), screenshots or renamed files; changing the setting deletes nothing by
  itself. A recording is refused with less than 1 GB free, a replay save when it would not fit.
- A session ends when the game exits or its window closes; re-arm is safe. Replay-only mode exists.
- Soak: 10 min, memory flat (~125 MB), A/V durations agree within 0.1 s.

## 5. Audio
- Capture format fixed at 48 kHz stereo f32 through WASAPI auto-convert; AAC in MKV, by default **one track per enabled source**
  (system, microphone).
- **Track layout (2026-12-23, `audio.tracks`, `mixer.rs`):** `separate` (default) or `mixed` = both sources in one track.
  With one source on, both give the same. Applies at the next arm; per game with `audio_tracks`.
  Tracks are named in the file (title "Game", "Microphone" or "Mixed"; `mux.rs`), which the editor and Info show.
  - Mixed: the capture workers hand their samples (after push-to-talk) to one mixer in front of a single AAC encoder.
    Samples are placed by capture time (QPC) on a shared 48 kHz timeline: an average drift over 1 ms is taken up by single
    samples, a step over 20 ms is a gap (silence) or an overlap (dropped).
  - The mix leaves in whole AAC blocks as soon as every connected source has delivered. A connected source that stops
    delivering holds it back at most 0.5 s; a lost device not at all. The track then continues with the rest or silence.
  - Sources are added unchanged; sums beyond full scale are clipped, not levelled.
  - Script-tested for layout, gaps and length (`tools\automation-check.ps1`), summing and clock drift only unit-tested;
    **not yet listened to with real sound**.
- Device per source by **name** in config (`audio.system_device`, `audio.microphone_device`). `system_device`
  matches an output (loopback) first, else an input (e.g. Wave Link mixes); `microphone_device` matches inputs.
  Empty = Windows default endpoint and follows default changes; a pinned device does not. Reconnects on loss.
- **No automatic gain or levelling, ever.** The recorded level is the device's level unless the user configures gain.
- **Microphone modes** (`audio.microphone_mode`): always on or push-to-talk; the UIs add "off". Push-to-talk writes silence
  unless `hotkeys.push_to_talk` is held (plus 250 ms), so the track stays continuous; system audio is never gated. The key
  is only read (`GetAsyncKeyState` per audio packet), never registered or intercepted, so it can be the game's own key.
  Mode and "off" apply to a running capture at once; a microphone that was off when capture started has no track until
  re-armed. Known limit: with an elevated window in front Windows hides key states, so the track stays silent.
- Diagnostics: silence note after 10 s (log only); per-source level/device in `--status`; `--audio-devices`,
  `--audio-level`, `--audio-tone`.
- **Live levels (2026-12-23, `meters.rs`):** computed only while someone subscribes to `Topic::Meters`. The session's audio
  workers hand over the peak they already compute (atomics, no lock); a source no session records is opened by a
  short-lived monitor thread, so devices can be checked before a game (Windows then shows the microphone as in use). One
  stream at the highest requested rate (1-20 Hz). An enabled source missing from an event = device unavailable. The app
  and sidebar subscribe only while their Audio view is visible (the app also stops while minimised); not in the popup.
- Devices are picked from `ListAudioDevices`; the setting stays a name. Script-tested (`tools\meters-check.ps1`, 16
  checks, system source only); confirmed by hand with real sound.

## 6. Files, config, logs
- Output: `<root>\<exe>\<exe>_yyyy-MM-dd_HH-mm-ss[_Replay].mkv`; display capture uses `Desktop` as the folder.
  Root = `output_directory` (absolute) or `Videos\Latch`. Name collisions get a suffix.
- Config: `%APPDATA%\Latch\config.json`, written with defaults on first run. A broken file is reported and left
  untouched; defaults apply until fixed. Read only at engine start. The engine replaces the whole file (pretty JSON,
  every key with its current value; written beside it and renamed, so nobody reads half of it) when a setting is changed over IPC (`SetConfig`, `SetCaptureTarget`), so a hand edit made
  while the engine runs can be overwritten: edit with Latch exited.
  Keys: `output_directory`, `recording_includes_replay`, `notifications`, `overlay_notifications`, `notification_types{capture,capture_switched,replay,replay_saved,recording,screenshot,problems}`, `notification_position`, `notification_seconds`,
  `overlay_sidebar`, `sidebar_side` (`left`, `right`), `sidebar_monitor{mode,name}`,
  `monitor{view,detail,graph,position,text_size,contrast,background,visible_to_capture,fps_without_hook,draw_in_game}`, `status_indicators{recording,replay,microphone,position}` (s10), `allow_hook_with_anti_cheat` (s2),
  `vulkan_layer`, `auto_capture`, `auto_capture_ignore`, `storage_limit_gb`, `bitrate_mbps`, `video_codec`, `capture_target`, `game_profiles[]` (s2; at most 100, one per program),
  `source_switch{second{mode,name,exe},return_with_game,keep_after_game}` (s2; `mode` is `game_display`, `display` with `name` or `window` with `exe`; both switches off by default),
  `replay{mode,duration_seconds,memory_bytes}`, `audio{system,microphone,system_device,microphone_device,microphone_mode,tracks}`,
  `export_audio` (`ask`, `merge`, `separate`; used by the app only), `start_engine_with_app` and `check_for_updates` (used by the app only),
  `hotkeys{save_replay,toggle_recording,toggle_replay,toggle_sidebar,screenshot,push_to_talk,open_popup,switch_source,toggle_monitor}` (only `open_popup`, `switch_source` and `toggle_monitor` may be empty = no shortcut, the default of the first two). Unknown/missing keys use defaults.
- The app's own state: `%APPDATA%\Latch\app.json`; a favourite is marked in the file itself; a project is `<recording>.mkv.latch` beside its recording; destinations for sharing are in `%APPDATA%\Latch\share.json` (all s8).
- Engine log (only with `--background`): `%APPDATA%\Latch\engine.log`.
- Start with Windows: HKCU `Run` value `Latch` = `"<engine exe>" --background`, written via `reg.exe`
  (shortcut: swap for the registry API if startup handling grows). State is cached in the engine; toggle via IPC
  `SetAutostart` or CLI `--autostart on|off` (the CLI writes the registry directly, so the engine cache can be stale
  until restart).

- **Version and releases:** one version for all programs, `[workspace.package]` in `Cargo.toml` (semantic versioning, `0.1.0-alpha.1`). `tools\release.ps1` builds the installer from a clean tree into
  `artifacts\release` with a template for the notes. The tag is `v<version>` and the file `Latch-Setup-<version>.exe`: the app looks for exactly these names.

## 7. IPC
- Named pipe `\\.\pipe\latch-control-v1`, byte mode, **one server instance**, one JSON request line and one JSON
  response line per connection, max 64 KiB. Server survives bad/silent/dropped/concurrent clients. Client
  (`latch_shared::request`) retries while the pipe is busy (up to 25 s: arming can hold the server for 20 s) or
  briefly missing (100 ms).
- Envelope `{version, id, command}` / `{version, id, ok, status, error, sources}`; `version` is 1 and checked.
- Commands: `StartCapture{pid,backend}`, `StopCapture`, `SaveReplay`, `StartRecording{include_replay}`,
  `StopRecording`, `TakeScreenshot`, `SetReplayEnabled{enabled}`, `AddMarker{label}`, `SetCaptureTarget{target}`,
  `ListCaptureSources`, `ListAudioDevices`, `SetAutostart{enabled}`, `QueryStatus`, `Shutdown`, `SwitchSource{second}` (answered
  at once; the change follows with the new source's first picture), `NextMonitorView` (off, bar, panel; saved), `SetFpsAccess{allowed}` (answered at once; Windows' prompt
  decides, s10).
- `EngineStatus`: capturing, recording (+`recording_seconds`), replay_enabled, retained_seconds, replay_bytes,
  encoded_frames, dropped_capture_frames, save_in_progress, capture_backend, executable, capture_target, autostart,
  audio[] (source, device, connected, peak, silent_seconds), last_error (real problems only; notes go to the log),
  last_saved (path of the last replay, recording or screenshot since the engine started; the file may be gone),
  can_switch_source, second_source (its label while it is captured instead of the game), switching_source (a change waits),
  monitor_view (the shortcut changes it while a UI is open), fps_access (`not_allowed`, `sign_in_again`, `allowed`), protected_programs[] (exe, evidence; s2).
- **Config IPC (2026-12-22):** `GetConfig` returns the engine's settings in `ControlResponse.config`; `SetConfig
  {config}` validates (invalid -> error, nothing changed), saves config.json, stores and applies: notification flags at
  once; hotkeys and `overlay_sidebar` re-registered live on the hotkey thread (combinations that fail to register are
  listed in `ControlResponse.restart_required`); `vulkan_layer` always needs a restart; capture/encode/replay/audio/
  output settings apply at the next arm (the source switch's at once). Clients must edit a fresh `GetConfig` copy. Script-tested (`tools\config-check.ps1`).
- **Push channel (2026-12-22):** `<control pipe>-events` (`latch-shared/src/events.rs` defines the wire types; engine
  `events.rs` serves). Client writes one `Subscribe {version, topics}` line, then reads `EventMessage` JSON lines:
  `status` (snapshot on subscribe, then on change; fast-changing counters at most 1 Hz, UIs extrapolate clocks),
  `notification` (typed `NotificationKind`, raised wherever the tray notifies), `meters` (levels, s5). Many subscribers; each has a bounded queue + writer thread, a slow/dead one is dropped, the engine never
  blocks. Client helper `latch_shared::subscribe`. The popup now subscribes instead of polling (sources still fetched once
  on open; reconnects at most once a second while open). Script-tested (`tools\events-check.ps1`, 8 checks, isolated).
- CLI (`latch-engine.exe --…`): `--serve --background --arm --disarm --start --save --replay --stop --switch --status --target
  --sources --autostart --audio-*` plus spikes/diagnostics (see `--help`).

## 8. Control surfaces (current)
- **Hotkeys** (global, registered on the engine's hotkey thread; unavailable ones are logged and skipped):
  the keys of ShadowPlay: save replay `Alt+F10`, toggle recording `Alt+F9`, arm / toggle replay
  `Alt+Shift+F10`, screenshot `Alt+F1`. The NVIDIA overlay owns them while it is on: a notification at the engine's start names the ones
  that are taken, and the app offers a Ctrl+Alt preset (`Hotkeys::ctrl_alt`). `open_popup` (none by default, so that it takes no keys from games)
  opens the tray popup at the icon and closes an open one; Delete or Backspace removes it in the app and the sidebar. Requests run on worker threads so a slow arm never blocks the tray.
  `switch_source` (none by default) switches the source (s2) and is removed the same way, as is `toggle_monitor` (Alt+R, also ShadowPlay's; off, bar, panel; s10).
- **Tray icon** (engine, same thread's message loop): the app's mark (ring with an arrow head) drawn at the size of the taskbar's
  scaling: grey without a dot = not armed or replay off, green with a small dot = replay armed, red with a large dot =
  recording; tooltip `game · replay M:SS buffered · recording`; re-added if Explorer restarts; a 2 s timer (1 s while the source can switch) polls status
  (this also lets the engine reap ended sessions). Click opens the popup; the native menu is only a fallback when
  `latch-popup.exe` is missing.
- **Tray popup** (`latch-popup`): engine spawns it with the icon's rectangle (`Shell_NotifyIconGetRect`, cursor
  fallback; `--popup left top right bottom`, physical pixels) and grants foreground permission. Placement: icon on the
  taskbar (anchor outside the work area) = against the taskbar edge next to the icon, like Windows' own flyouts; icon
  in the overflow flyout (anchor inside the work area) = beside the flyout window under the icon, never on it. The
  popup logs `popup: anchor ... -> x,y` to the engine log. It hides from taskbar/Alt-Tab, rounds corners (DWM), takes
  focus (retried for ~1.5 s because the overflow flyout re-takes focus after the click), and quits on Esc or any
  foreground change once it has had focus (WinEvent hook, no polling). Software renderer (no GPU context); subscribes to
  status events **only while open** (push channel, s7). Content: state card (program, replay or recording time, backend) with Save
  replay, Record, Start / Stop capture; Instant replay and Start with Windows as switches; capture-target selector (four modes, window
  and display pickers, unavailable targets shown with a warning); the last saved file with Show in folder; a note on what the captured game's profile overrides; Open Latch (starts `latch.exe` next to it), Exit. Says when it is
  connecting, when no engine runs (Start engine) and when that failed. No audio meters. 320x630 logical px, worked out from the target
  monitor's scaling because it is anchored to a screen edge; on a shorter monitor it is as high as fits and its cards scroll.
  While the capture can switch its source (s2), the state card has a button for it and names what is captured instead.
  It takes the focus the way the sidebar does, also from the overflow flyout (Esc works there; script with real clicks, 2026-12-27).
  **Windows limitation:** the overflow flyout dismisses itself when it loses activation and the pointer is not over it;
  no supported API keeps it open, and Latch does not manipulate the shell. Pinning the icon to the taskbar avoids both.
- **Look and controls (2026-12-24, `latch-shared/ui`):** `theme.slint` holds every colour, text size and spacing, `icons.slint` line
  icons as paths, `controls.slint` the controls of the app, sidebar and popup; `latch-overlay/ui/widgets.slint` only settings controls built from them. Only scroll bars and the menu of a text field
  are still Slint's own. Every control has hover, pressed, disabled and focus states; Tab reaches it, Space and Enter press it. A mouse click does not move the focus, so the player's keys
  keep working; the window's own `FocusScope` is no tab stop and takes the focus back when a focused control goes away.
  - Settings `appearance.theme` (`blue_grey`, `oled`) and `appearance.size` (`compact`, `normal`, `roomy`): app > Appearance, saved through `SetConfig`, applied at once. The size applies to the app only
    (popup and sidebar have a fixed width) and also sets its smallest width. `appearance.hover_preview` and `appearance.relative_times` belong to the library ("App").
  - Each program reads the look from config.json before its first picture (`stored_config`), also without an engine; it never writes the file. A popup or sidebar that is open keeps its theme.
  - *Contrast:* a test (`latch-app/tests`) computes every pair of text and area in both themes: at least 4.5:1 for text, 3:1 for marks, the focus ring and `outline`, the border of text fields.
  - `latch-app/tests/controls.rs` drives the controls without a window; with `LATCH_CONTROLS=<folder>` it also saves pictures of all of them in both themes and three sizes.
- **App (`latch-app`, `latch.exe`, foundation 2026-12-23):** normal window, software renderer, opened from the popup. A
  second start signals the first (named event per pipe name) and exits. It subscribes to status and notifications and has
  no polling timer; closing it leaves the engine alone. Its look: "Look and controls" below.
  - *Engine start (2026-12-24):* opening the app, also a second time, starts the engine if none runs (`start_engine_with_app`, on by default, read from config.json like the look; switch on the General page).
    An engine that was exited stays off while the app is open. A busy engine counts as running (its pipe is looked up), because a second one would empty its log.
  - *Main sidebar* (`navigation.slint`): Library and Settings (which reopens the last settings page), then two cards. It collapses to icons only, and is so by itself
    without the button while the window has no room for it open (186 px, 210 px in the roomy size, whose larger text needs it). *Storage card:* the size of all library files, and what is left of the drive or, with a
    storage limit, of the limit (the bar then shows what the limit counts and warns above 90 %); collapsed, only a small bar or ring (Appearance, `storage_ring`) with the same shares; a click opens General. *State card:* the captured program (or Display) with
    replay length or recording time, and the buttons Start (no engine), Start capture, or Save replay and Record / Stop recording, plus the source switch (s2) while possible.
  - *Small windows and states (2026-12-25):* the smallest window is 840x400 (780x400 compact), so that it fits a 1280x720 screen at 150 %. A missing or unreadable library folder, an engine that does not start,
    a file without a picture and searches without a match say so and offer the next step. Tab stays inside an open dialog; the focus goes back to the window when its control goes away.
    `look_test.rs` draws all pages at these sizes and at scales 1 to 3 without a window and walks them with Tab; `LATCH_LOOK=<folder>` saves pictures.
  - A second column lists the folders (Library) or the settings pages (Settings); the player has neither.
  - *Library* (`library.rs` files, `folders.rs` what is shown, `gallery.rs` page and loading): scans `<output folder>\<game>\` for recordings (`.mkv`), exports (`.mp4`) and
    screenshots (`.png`), one level, links not followed. Rescans on open, F5, saved/ended notifications and 1 s after a recording starts (the file appears with the next
    keyframe). The folder comes from `GetConfig`; without an engine config.json is read, never written.
    - Folders: All videos (all but screenshots), Captures (recordings, replays), Edits (clips, exports), Favourites, Screenshots, Projects (below); Favourites and a game's folder can hold any kind.
      Games shows all games on one page in the same views, with search, order and a menu (Capture settings, Choose picture...); its arrow opens and closes the list. A game's picture is the one
      the user picked, else its newest file; in the list its program's icon comes first (path noted when the game is captured, `programs.rs`). Nothing is downloaded. Every folder shows its number of files, and a dot if one is new: made after the app
      first ran and not opened in it.
    - Views: By date (large previews under a heading per day), large previews, small previews, list, details. By date needs the order of time; another order shows large previews.
    - Sort by date, name, size or length (not screenshots), either way; the columns of Details also sort by game and type. Filter: All, Replays, Recordings, Clips (with
      exports; not in Captures); none in Edits and Screenshots. The view is remembered; folder, filter and order are not.
      Search (Ctrl+F) needs every word in the name or the game; a second filter chooses one game. Both start anew with another folder.
    - *Selecting* (`selection.rs`): Ctrl+click toggles, Shift+click takes a range, Ctrl+A all shown; the next plain click anywhere or Esc only ends it. The Select button ticks files instead
      until Done or Esc, and ticks stay through a search. A bar (and the menu of a selected file) offers Favourite, Export and Delete for all, the menu Share too. Export writes each whole video to an MP4 of its
      own with an optional size limit; a file that fails does not stop the others.
    - *Hover preview* (`preview.rs`): after 350 ms on a tile, twelve key pictures spread over the file, two per second, decoded once and shown three times, then it ends. No sound, one
      low-priority thread. The file is opened so that it can still be renamed or deleted and does not count as in use.
    - The title is the file's name. The line under it leaves out what the folder, filter or heading already says; in Edits, instead of the type, a second line names the recording it was made
      from, found by name ("Recording not found" after a rename or delete). The time is the one in Latch's file name, for clips, exports and other names the file's time.
      `appearance.relative_times` shows "2 h ago" instead, except under a day heading and in Details.
    - *Rename* (F2) never replaces a file. The name Latch gave is kept in an NTFS stream `latch.name` (`latch-shared/src/original.rs`), so type, time and the link to clips stay. The storage
      limit goes by the present name: a renamed recording is neither counted nor deleted.
    - *Info* (Alt+Enter, `details.rs`): read from the file's headers with FFmpeg when asked. Arrow keys, Home and End move between files; the row scrolls into view.
    - A click (or Enter) opens the player, a screenshot the default app. Right-click: Play, Edit (E), Export (X), Share... (S), Open the recording (of a clip), Favourite (F), Rename, Show in folder, Info, Delete (Del); the keys act on the
      file with the focus. A file in use offers only Show in folder. Delete asks, then moves the file to the Recycle Bin.
  - *Length and picture* come from the Windows shell (`PKEY_Media_Duration`, `IShellItemImageFactory`, cached by Windows), not from FFmpeg, on one background thread that
    takes the newest wish first. Only files that come into view ask. The previews are sized for the open main sidebar, so collapsing it does not change them. Pictures are made at their exact pixel size, again when it or the file changes, and kept for
    about four screens. The lengths of all files are read only when sorting by length.
  - *App state* (`memory.rs`, `%APPDATA%\Latch\app.json`): main sidebar collapsed, games list closed, view, opened files, and pictures and program paths of games. Not in config.json: only the app needs it, the engine
    is the only writer of the settings, and it must work without an engine.
  - *Favourites* (`latch-shared/src/favourite.rs`): an NTFS stream `latch.favourite` of the file itself, so there is no list to keep in step. It follows a rename or move on NTFS
    and is lost on drives without streams. Setting it keeps the file's change time. The storage limit neither counts nor deletes favourites.
  - *Player (2026-12-23, `player.rs`, `speaker.rs`):* FFmpeg (the shipped DLLs) decodes on one thread per open
    file: H.264 on the CPU, HEVC and AV1 on the graphics card (below); swscale (on several threads) makes RGB pictures at the size shown, so the UI only copies them; picture
    buffers are reused, because allocating one for a 4K window takes 10 ms. All audio tracks are summed with the levels of the edit (clipped,
    never levelled automatically) and heard on the Windows default output; the picture follows the audio device's clock, and
    late pictures are skipped, so it cannot fall behind the sound. Without a usable
    output it plays silently on the system clock. Untagged files are read as BT.709 limited range, which is what Latch records.
    Seeks are exact (decoded from the key frame before). Paused, minimised (pauses) or closed = no work.
    Measured: 1440p60 0.9 cores, 4K60 100 Mbps 2.6 cores, 300 MB while open (small view); a 4K60 replay in a
    maximised 4K window 3.1 cores with 1156 of 1162 pictures shown; seeks 0.15-0.45 s.
    Chosen over Media Foundation, which plays one audio track at a time and would not serve trim and export; CPU decoding
    sustained 176 fps at 4K, D3D11VA with read-back 203 fps, so GPU decoding only saves CPU.
    HEVC and AV1 (2026-12-25) use NVDEC (`hevc_cuvid`, `av1_cuvid`), as software is too slow for 4K60 at high rates: at 100 Mbps HEVC 94 and AV1 74 pictures per second with 4 cores
    (AV1 at 1440p: 44), on the card 450 and 341 with 0.1 cores, longest seek 0.3-0.4 s instead of 1-2 s. A 4K HEVC file takes about 410 MB of video memory while it is open. If the card cannot decode a file, or gives
    errors only, software goes on with the next picture. The pictures are identical. Previews decode their one picture in software.
    HDR recordings (2026-12-25, `tonemap.rs`) are shown as SDR with the curve of the engine (`latch-shared/src/tone.rs`), so that they look like an SDR recording of the same game: player, hover
    preview and library pictures (Windows' own come out flat, so the app makes them from a key picture; other files cost one look at their header, 0.3-6 ms). Within 1 of 255 of the exact
    values. The colours are mapped on the processor: 4K60 in a 4K view 70-75 pictures per second with 3.4 cores (busy machine).
    The file is opened so that it can be renamed (F2) and deleted meanwhile (`open_shared`).
  - *Page (`player.slint`, `editor.slint`, `editor.rs`):* large picture, the waveform directly below it, one row of icons (a second one in narrow windows), and a side
    panel that can be closed (remembered) with Details and, while editing, Export. F shows the picture in fullscreen; its controls hide while it plays and the pointer rests.
    Playback volume (speaker with a slider on hover, wheel over it or the picture, M) never affects a saved file.
    A recording opens plain; Edit (E, I or O; also in the library's menu) shows tracks, parts and export at the same position. Done or Esc hides them and keeps the edit (as a project, below); Esc again leaves the player.
    UI state only, in the Slint global `Editor` and `editor.rs`; the engine knows nothing of it.
  - *Trimming (2026-12-23, `trim.rs`):* in editing mode, mark the first and last picture (Start / End, keys I and O;
    `,` and `.` go one picture back or on). The original is only read.
    **Exact without re-encoding the file:** packets are copied; only the pictures from the start to the next key picture (at
    most 2 s) are encoded again with FFmpeg's NVENC encoder for the recording's format (about 44 dB). They are stored under the recording's own header, so
    this is done only if both encoders' headers agree in everything that affects decoding (`latch-shared/src/matching.rs`,
    `same_decoding`; level, tier and VUI may differ). A test in `nvenc.rs` compares them for all formats at six sizes, so changing the
    engine's encoder settings means changing `matching_encoder` too. Other files (or no NVENC) start at the key picture
    before, and the app says by how much and why. The end is always exact, as Latch records no B-frames. Sound is cut to
    whole AAC blocks (21 ms) inside the range.
    Name: `<recording>_Clip[_NN].mkv` next to the recording, written as `.mkv.part` and renamed without replacing. The
    storage limit ignores clips (`latch_name` does not match them). One clip at a time on its own low-priority thread;
    closing the window asks to wait or cancel.
    Measured: 5.5 s of a real 1440p60 replay 0.5 s; 40 s of 4K60 at 100 Mbps (520 MB) 2.1 s. In both, the copied pictures are
    identical, the re-encoded ones have a PSNR of 50 dB (luma), and software and D3D11 decoding agree.
  - *Editor (2026-12-24, `parts.rs`, `waveform.rs`, `timeline.slint`):* the editing mode has a timeline with the sound of every
    track, zoom (wheel at the pointer, Shift and wheel to move, + and -) and any number of parts. I and O mark the selected part, N starts another, S splits,
    Delete removes, L loops, a click selects. The ends of the selected part can be dragged; the picture there is shown and the
    end goes to a real picture when let go. An end that is not marked reaches to the neighbouring part or the end of the recording. Parts stay in the
    order of the recording, may overlap when marked so, and are kept in the project.
    **Several parts** are saved joined (Stitched) or in a file each (Clips; `trim::write`), as MKV or MP4; Uncut saves the whole recording. A join copies like a single clip, every part with its own exact
    start. Copied sound consists of whole AAC blocks (21 ms), so each part's sound is moved by less than one block to follow the
    part before without a gap; the error does not add up. With a size limit or picture size the parts are first joined in a
    temporary MKV next to the export (needs that much free space), so that all passes read one plain file. Files with B-frames (Latch's own size-limited
    exports) cannot be joined; the app says so and offers separate files.
    **Levels** (`levels.rs`, `Command::Levels`, `player::level`): 0 to 200 % and mute for each audio track, one for the whole edit, heard in playback and saved. Dragging the waveform up or
    down (it catches at 100 %), Ctrl and wheel over it or the wheel over the track's name change it; a double click, or a click on the percentage, sets it back. Combine tracks shows one
    waveform and changes all tracks together, keeping their ratio; there is no such button with one track. Peaks stay as recorded and are only drawn with the level.
    In the saved file a changed track is decoded and encoded again (AAC 256 kbps, stereo, clipped); the others and all pictures are copied; a muted one is left out.
    **Waveform:** read once per opened recording, on a thread in Windows' background mode (disk too), one peak per 10 ms; the
    file is released when the player is left. 5.6 GB (5 minutes of 4K at 150 Mbps, probably cached by Windows) took 1.4 s; drawing 0.5 ms.
    **Loop:** the player goes back to the start of the part, which decodes from the key picture before, so a short pause can be seen.
  - *Projects (2026-12-25, `projects.rs`, `latch-shared/src/project.rs`):* parts, levels, names and export choices are saved by themselves half a second after a change, and with the position when editing ends, the
    player is left or the app closes. One project per recording, as JSON in `<recording file>.latch` beside it, replaced whole. While editing the file always exists, so that the storage limit cannot delete the recording; it stays with a part, a changed level or a typed file name, not with
    export choices alone, unless it has a name of its own. Opening the recording anywhere brings the edit back; marks beyond its end are moved.
    A file that cannot be read or is from a newer version is reported and never overwritten.
    The Projects page lists them with the recording's picture, parts and last change; opening one goes on at the last position, Rename changes only the project's name, Delete moves only its file to the Recycle Bin.
    Renaming a recording in the app takes the project along. Deleting one says that it has a project; the project stays, shows "Recording missing" and works again when the file is back. The storage limit neither counts nor
    deletes a recording with a project.
  - *Export panel (2026-12-23, `export.slint`, `plan.rs`):* in the side panel while editing: list of parts, how they are saved, format (MP4, or MKV as recorded), size limit, picture size, audio tracks,
    file name, expected result, progress, and after saving Show in folder and Share. Clips have a name each and the same settings or own ones per part (those of the selected part are shown). `plan.rs` makes the
    list of files from these choices; it has no UI. A name that is taken or not allowed is refused before starting; if
    it is taken meanwhile, the file gets a number.
    **Expected result** (`Shrink::expect`): a copy's size comes from the places of its first and last picture in the file. Otherwise pieces
    of a second (one per 15 s, 8 to 16) are encoded as one short recording, 0.3 s after the last change, stopped when something changes.
    The export starts with the picture size found. Measured on real recordings: 2-7 s; the picture size was right each time.
    Four pieces were too few for 53 s and for 5 minutes (a larger size expected than made); with eight the size of the file is still only known
    within about 25 %, so a second pass is normal.
    **Fixed picture size:** with a limit it is never changed; without one samples find the quality level that gives the
    average quantiser for that size (22, 20, 19 for 1440p, 1080p, 720p and below; `GOOD_QP`), then one pass at 90 % of the recording's bit rate at most,
    so the file is smaller than the recording (often not by much for recordings at 15 Mbps).
    One fixed level does not fit: fast foliage needs about 15 levels less than a menu. Expected within 14 % on real recordings; the panel says "roughly".
  - *MP4 export (2026-12-23, `trim.rs`):* saves the parts, or without any the whole recording, on the same copy
    path (exact start included) with FFmpeg's MP4 muxer. The index is at the front (`+faststart`), so sites can play the file
    while it loads; FFmpeg moves the data once more for this at the end, which cannot be cancelled. A whole recording keeps its
    name (`<recording>.mp4`, then `_02`); a clip never gets a number that an MKV clip already has. The storage limit ignores MP4.
    Several audio tracks: merged into one or kept separate, by the `export_audio` setting (Audio page; default: both offered
    in the panel, merged preselected). Merging uses the player's decoder and mix (unchanged levels, clipped) and
    FFmpeg's AAC encoder at 256 kbps with its `fast` coder: on real sound twice as fast as the default coder at 192 kbps and
    closer to the original (SDR 39 against 36 dB). A single track with an unchanged level is always copied. Track names are kept; in MP4 as `handler_name`, where players look for them.
    Measured: a 22 s 4K replay 0.1 s, decoded pictures identical; 3:42 with two tracks (200 MB) 0.3 s, merged 7 s.
    HEVC and AV1 recordings become H.264 in an MP4 (2026-12-25, `Mp4::h264`, `shrink.rs`), as MP4 is for sharing and not every site and player takes the others: in
    their own size with the quality of a fixed picture size, at most 1.5 times the recording's bit rate. "HEVC, original" in the panel copies instead; HEVC is then tagged `hvc1`, which Apple's players want.
    HDR recordings become SDR (8 bits, BT.709) whenever their pictures are encoded again, also with a limit or picture size; only MKV and "HEVC HDR, original" keep HDR. Clips and joins are exact in 10 bits
    and keep the colour tags and the mastering display.
  - *Size limit (2026-12-23, `shrink.rs`):* full quality, 10, 25, 50, 100 or any number of MB (1 MB =
    1,000,000 bytes). A copy is tried first when it might fit. Otherwise the part is decoded (NVDEC), scaled
    (`scale_cuda`, Lanczos) and encoded (H.264 NVENC, P4, HQ, B-frames, quarter-resolution multipass) without leaving the
    graphics card. All pictures and the frame rate are kept, the start is exact, colours are tagged BT.709.
    **The limit always holds:** the sound is encoded first, so its size is known; the pictures get the rest. The encoder is aimed by
    its constant quality level (fractions allowed), because asked for a bit rate it makes the same file for a wide range of rates and
    then one 30 % larger. Samples (below) find picture size and level; then the whole part is encoded, and again with a corrected level
    if it is too large or under 90 % full. A pass stops only at 1.5 times the limit, as a calm start says nothing about the rest.
    **Picture size** (own, 1440, 1080, 720, 480): the largest whose average quantiser is within a limit of its own (33, 38, 43 for 1440p,
    1080p, 720p, and 4K like 1440p; `MAX_QP`), because blocks cost more in large pictures and a table by bit rate would be wrong: at the same rate fast
    foliage looks best at 720p and a menu in full size. If the next larger size nearly fits, it is sampled too, as the estimate from the
    smaller one is up to 3 too high for calm scenes. Usually 1-3 passes, at most 6; then it says that the part
    is too long. Sound gets a tenth of the file, 64-192 kbps per track; at 128 kbps or more unmerged AAC is copied.
    Measured (RTX 5080, script; 1440p60 clips): 53 s to 10 MB 6 s, 25 MB 16 s, 50 MB 26 s; 97 s to 25 MB 14 s; 5 minutes to 10 MB 33 s,
    50 MB 71 s, 100 MB 118 s; 93-99 % of the limit used.
    **During a capture** it is not throttled: next to an export that encodes 4K, a second 4K encode with settings like the
    engine's still ran at 115 fps (286 alone) and one paced at 60 fps kept up; compute load 4-10 %. Cards with one encoder
    should have about half of that (not tried). Not measured: the engine itself, and a game's frame rate.
  - *Sharing (2026-12-28; library, player and finished export, not in the popup or sidebar):* three ways, all only when the user acts.
    - **Drag** (`drag.rs`): files in the library (one of several selected ones takes all), the picture of the player and the card of a finished export can be dragged into another program as a copy. Slint has no drags to other
      programs, so it is `SHDoDragDrop` with the shell's own data object. That call lasts until the button is released; it starts from a Windows timer instead of a Slint event, so that the window goes on drawing. OLE
      takes the release of the button, so the window gets `PointerExited` before, and `WM_LBUTTONUP` and `PointerExited` again after it. `Press.draggable` tells a drag from a click (4 px).
    - **Copy** (`clipboard.rs`): puts the files on the clipboard as Explorer does (`CF_HDROP`). Discord in a browser pastes only the first of several files, which the note says; dragging gives it all.
    - **Send** (`sharing\`): to one or several saved destinations, by a click in the dialog.
    - An MKV becomes an MP4 (H.264, merged sound) by a normal export next to it before it is copied or sent, within the limit typed in the dialog (remembered, default 20 MB); that file is used again while the app runs. There
      is no time for that in a drag, so a recording goes as the MP4 made before, or not at all with an explanation. MP4s and screenshots go as they are; the dialog warns when one has more than a destination takes.
    - `sharing\` knows neither the window nor exports: `store.rs` keeps the destinations (`share.json`, s6; what is needed to send is encrypted for the Windows user with DPAPI, entries it cannot read stay in the file, a damaged
      file is never replaced), `queue.rs` sends one file after the other on its own thread with its own progress and Cancel (exports go on beside it; the app asks before it closes or updates during either), and a service
      is a `Provider`. `share_page.rs` connects them with the dialog, the bar at the bottom of the window and the settings page Integrations.
    - Discord (`sharing\discord.rs`) is an optional provider for channels of servers where the user may manage webhooks. "Connect Discord" opens Discord's page in the browser (OAuth2 with PKCE, scope `webhook.incoming`, no client
      secret); `signin.rs` waits for the answer on 127.0.0.1 (port 47811, 47812 or 47813, at most 5 minutes, only a request with the right `state`). Only the webhook is kept; the tokens for the account are dropped. A pasted webhook link
      works too. Removing a destination asks first, and deletes the webhook at Discord only if the user chooses that.
    - Discord takes 20 MiB per file from a webhook ([reference](https://docs.discord.com/developers/reference)); the level of a server cannot be read with a webhook. So a destination begins with 20 MiB and learns: a larger file that
      arrives raises it, a refusal (413 or 40005) lowers it and offers to send a smaller copy.
    - Friends and group chats cannot be reached by a program: Discord offers other programs no way to send a file as the user. Hence dragging and copying. Latch never uses the user's account token and never operates Discord's window.
    - The ID of the application at Discord comes from `LATCH_DISCORD_APP_ID` when the app is built (`tools\env.ps1` reads it from `.tooling\discord-app-id.txt`), as Discord's terms keep it out of public source code. Without it "Connect Discord" is shown
      switched off with the reason, and the provider refuses before it looks at anything else, so nothing in the app can start the sign-in; webhook links, drag and copy work as always.
      `tools\installer.ps1` builds without the ID and packs no file that contains it; every other build on a PC with the file has it. Tests: `LATCH_SHARE_URL` replaces Discord's address, on `http://127.0.0.1:<port>/` only, and `LATCH_SHARE_SIGNIN` names a file that gets the address of the sign-in instead of the browser.
  - *Files in use:* a file is "in use" when Windows refuses DELETE access with full sharing. FFmpeg's writer does not
    share deletion, so a recording in progress cannot be deleted, and the engine needs no extra status field.
  - *Settings (rebuilt 2026-12-24, `settings.slint`, `settings.rs`):* pages Capture, Games, Audio, Shortcuts, Storage, Appearance, Performance monitor (s10) and General in groups; cards with name and
    explanation left, control right (below it in narrow windows). Everything in `EngineConfig` except the replay mode, plus Start with Windows; disabled with a Start button without an engine.
    - Capture has the second source and the two automatic returns of the source switch (s2), Shortcuts its key.
    - Every change is shown at once and handed to the engine through a queue, one after the other, each on a fresh `GetConfig` copy; if one is refused, the engine's settings are shown again.
    - Typed values are stored after 1 s without typing, on Enter, when the field loses the focus, and when the page or the window is left. The storage limit is only stored on Enter and dropped otherwise:
      a half-typed one could delete recordings. Wrong numbers are explained in the row and never sent.
    - Consequences are told while typing: size per hour, memory the replay needs and the length that fits the limit, space used against the storage limit; also shortcuts with the same keys.
    - A game's own settings have a page of their own; "Default (...)" names the general value. Push to talk can be set to a mouse button.
    - Search over all settings (Ctrl+F): every word has to occur; a result opens its page, scrolls to the row and marks it, and Tab goes to its control. The list is `INDEX` in `settings.rs`; a unit test
      compares it with the rows in `settings.slint`.
    - "Reset to defaults" at the end of a page (not on the list of games) sets only that page back, on a game's page its own settings, after a question; it is off while nothing differs. `reset_page` is the list of what belongs
      to a page: a new setting has to be added there (a unit test notices). "Ctrl+Alt preset" on Shortcuts sets keys that work beside the NVIDIA overlay, except push to talk. On Shortcuts both ask only if the user's own keys would be lost.
    - Script-tested (`tools\app-check.ps1`); the folder dialog, Show in folder, Open folder and Open in default app are not covered by the script (they open other windows).
  - *Updates (2026-12-26, `update.rs`, `update_page.rs`; General page):* when the app opens (`check_for_updates`, on by default) or on "Check now" it reads the list of releases on GitHub over WinHTTP (`http.rs`, also used by sharing; a request that sends something follows no redirect) and offers
    the highest version by semantic versioning; pre-releases only to a pre-release. Nothing is downloaded before a click. The installer goes to `%LOCALAPPDATA%\Latch\updates`, is checked against the size and SHA-256 that
    GitHub reports, and stays open without write sharing until it has started. It runs with `/UPDATE /D=<own folder>`: closes the app and the engine (a recording is saved), swaps the files, rolls back if anything fails, and starts both again.
    A file that is being exported blocks it. Copies without the `installed.txt` of the installer only get a link to the download page. Releases have no signature of their own. Tests: `LATCH_UPDATE_URL` names another list, on 127.0.0.1 only.
- **In-game sidebar (2026-12-22, in the shared look since 2026-12-25, off by default):** `overlay_sidebar: true` registers `hotkeys.toggle_sidebar`
  (Alt+Z). The engine spawns `latch-overlay.exe` (Slint, software renderer) on the monitor `sidebar_monitor` names:
  `primary` (default), `focused` (the foreground window's), `mouse` or a `display` by its Windows name (`focused` while it is not connected; app and sidebar > General, from the next opening). It is docked at the edge `sidebar_side` names (`left` by default, `right`; app and sidebar > General; an open sidebar moves at once when
  it is changed there), full height, 380 logical px but never wider than the monitor, topmost, frameless tool window, per-monitor DPI. It takes
  focus; Esc, focus loss or the hotkey again exits the process, so nothing renders or subscribes while closed. View stack
  with back arrow. Main view: state card with Save replay, Record, Start / Stop capture (control IPC + status subscription); Instant replay;
  microphone mode (always on, push to talk, off); screenshot; Settings. Settings (via config IPC, fresh copy per edit): Capture (target), Quality and
  replay (quality presets and format, stored at once; bitrate, replay length and memory; pre-roll), Audio (sources, device pickers, live levels, track layout), Shortcuts (key capture, Esc
  cancels), Storage (folder, storage limit; a typed limit counts only once applied), Notifications, General (side, monitor). Monitor beside Settings opens the performance monitor's view, detail, look and shortcut (s10). Pages scroll when the screen is low (also PageUp, PageDown). Nothing is animated and an
  unchanged status draws nothing. Focus: the key scope is
  re-focused on every page change and shortcut capture; if another window takes focus within 750 ms of the sidebar
  activating (a late activation or a game reclaiming focus) and no mouse button was pressed, it takes focus back once, otherwise focus loss closes it.
  Closed with Esc, its button or the hotkey while it is in front, it gives the focus back to the window that had it (`give_focus_back`), and it frees a
  pointer the game holds when it gets the focus (`ClipCursor`).
  **The game must lose the focus once and cleanly**, or it keeps the mouse, or comes back without it: the window is shown without focus (`with_active(false)`), then
  `take_focus` asks for the foreground and, when Windows refuses because the mouse has moved since the hotkey, sends an empty mouse input first (retried every 30 ms, for up to
  2 s; it closes instead if the user has gone to another window). No `AttachThreadInput`. Real game: Valheim. Expected to fail with a moving mouse over a game that runs as administrator (untested). While a captured game's profile overrides general settings, Audio, Quality and
  replay and, for the microphone, the main view say which (`overrides_note` in `view.rs`; the popup too).
  The source switch (s2) is a button on the main view; the second source and its two options are settings.
  Taking focus can minimise **exclusive**-fullscreen games. `latch-overlay/tests/sidebar.rs` draws all pages without a window and with
  `LATCH_SIDEBAR=<folder>` saves pictures. Script-tested (`tools\sidebar-check.ps1`); **not benchmarked in a game**, input/FPS impact unmeasured.
- **Overlay notification (on by default since 2026-12-22, after the benchmark):** `overlay.rs`. Two separate
  settings: `notifications` is the master switch (false = no notifications at all); `overlay_notifications` chooses
  where they appear (true = own overlay, false = tray balloon). A key missing from config.json takes its code default
  (`#[serde(default)]`: both true); a key present keeps its value. Config files written while the default was false
  (any file the engine re-saved after a capture-target change before 2026-12-22) therefore contain
  `"overlay_notifications": false` and keep it until edited. `notification_types` has a switch for each of seven groups (`NotificationGroup`; app and sidebar > Notifications): a switch only
  silences what the user sees, overlay or balloon; the push channel always carries everything. A topmost,
  click-through, non-activating GDI window on the tray thread, at `notification_position` of the game's monitor (four corners or top centre, top right by default; beside a docked sidebar),
  hidden after `notification_seconds` (1 to 15, default 3),
  drawn only when shown. Colours of the chosen theme, copied from `theme.slint`; a mark at the left tells the kind (red recording, green on or saved, amber
  error, blue other); long text wraps to three lines. When on it replaces the balloon. Benchmark hooks: env `LATCH_OVERLAY_NOTIFICATIONS`,
  `LATCH_OVERLAY_DEMO`. A source switch (s2) names what is captured now.
- **Icon and program names:** `latch-shared/build/resources.rs` gives every program the app icon and a version resource, so Task Manager
  shows "Latch", "Latch Engine", "Latch Tray Menu" and "Latch Sidebar". It writes the `.res` file itself: no crate and no resource compiler.
  The icon is drawn by `tools\make-icon.py`.
- **DPI:** the engine is per-monitor-v2 DPI aware (set first thing in `main`), so the tray icon rectangle, monitor
  sizes and overlay placement are real pixels. The popup relies on this for its anchor.
- **Tray icon order:** Windows owns placement (overflow vs taskbar) and ordering; Latch does nothing to prevent
  dragging. The icon has no GUID, so Windows keys its settings on the executable path: a build in another folder
  (debug vs `dist`) is a separate entry and starts hidden again. A GUID would not help (it is bound to one path).
- **Notifications:** the engine raises tray balloons (config `notifications`, default true) for capture on/off, replay
  saving/saved/failed, recording started/saved, capture ended, refused commands. Windows' **Do not disturb** hides them while every call still reports success: measured 2026-12-26 with
  a test program that sends them as Latch does (on: gone after 40 ms; off: shown for 6.5 s, also with the icon refreshed right after). They are a fallback for the own overlay notification, which Do not disturb does not affect.

## 9. Testing
Unit tests: `cargo test --workspace`. Scripted checks are in `tools\`; dot-source `tools\env.ps1` first. They use a private `%APPDATA%`,
start hidden or off-screen test apps, never open user-visible programs and stop what they started. `LATCH_PIPE` (env)
overrides the control-pipe name for engine and clients, so a check can run beside an installed Latch without reaching it. Checks that find
Latch windows by class name **refuse to run while any Latch engine is running** (`Assert-NoLatchEngine` in `env.ps1`).

| Script | Covers |
|---|---|
| `e2e.ps1` | the packaged build end to end: hook and WGC, replay, recording with pre-roll, restart, re-arm, audio |
| `policy-check.ps1` | injection policy: which processes get the hook, no injection into an excluded program, into an anti-cheat copy only with both switches, turning them off during a recording |
| `gl-check.ps1`, `vulkan-check.ps1` | OpenGL hook; Vulkan layer; the monitor drawn in both |
| `monitor-check.ps1`, `monitor-settings-check.ps1` | performance monitor and status indicators over a test game; their settings and the anti-cheat switches in app and sidebar |
| `codec-check.ps1`, `hdr-check.ps1` | H.264, HEVC and AV1; HDR to SDR and HDR files |
| `target-check.ps1`, `foreground-check.ps1` | capture targets |
| `popup-check.ps1`, `sidebar-check.ps1`, `app-check.ps1`, `overlay-check.ps1`, `tray-check.ps1` | tray popup, sidebar, app, notifications, old tray menu |
| `automation-check.ps1` | automatic capture, game profiles, audio tracks, screenshots, push-to-talk, storage limit |
| `events-check.ps1`, `config-check.ps1`, `meters-check.ps1` | push channel, config IPC, audio levels |
| `installer\check.ps1` | install, update, rollback and uninstall in a scratch folder |
| `verify-mkv.py`, `compare-join.py`, `gl-frame-check.py` | checks of recorded files, used by the scripts |

### Results in real games
- Valheim at 4K: in one session 170 fps without Latch and 165 to 167 with it (1 % lows 97 and 92 to 93), with and without the overlay
  notification. The hook has since moved its mutex calls behind `Present`, for better 1 % lows.
- Valheim, windowed and fullscreen: window, fullscreen, foreground and display targets, separate audio tracks, repeated arming.
- Rainbow Six Siege X (BattlEye): WGC, as the anti-cheat rule intends.
- Not tested yet: a real D3D12 game, secondary-monitor and auto-hide taskbars.

## 10. Performance monitor and status indicators (2026-12-29)
Both off by default. The **monitor** is a bar or a panel (`view`; Alt+R goes off, bar, panel) with one `detail` for both: FPS; FPS details; also CPU and GPU use; everything. The
**status indicators** are small marks for a running recording (red dot and length, a warning after 5 s without a new picture), instant replay and an open microphone. They
have a position of their own and join the monitor when both share one. Settings: app > Performance monitor; sidebar > Monitor (without indicators and the FPS permission).

**Parts** (`latch-engine/src/monitor/`; one engine thread, no timer while everything is off):

| Module | Does |
|---|---|
| `manager.rs` | the thread: picks the game (the captured one, else a fullscreen one in front that the policy counts as a game), collects values, draws every 0.5 s, chooses game or window |
| `frames.rs`, `etw.rs` | frame times from the hook or layer; from Windows' event tracing |
| `sample.rs`, `dlss.rs` | load, temperature and memory; DLSS |
| `draw.rs` | pictures with Direct2D's software renderer: no graphics device of its own, nothing drawn if nothing changed |
| `feed.rs`, `window.rs` | hand the pictures to the game; show them in a window |
| `access.rs` | the right to read event traces |

In the game: `latch-hook/src/frames.rs`, `dlss.rs` and `monitor/` (hand-over, D3D11, D3D12, OpenGL), `latch-vk-layer/src/monitor.rs` (Vulkan).

**In the game or in a window.** Where the hook or the layer is loaded and the policy (s2) still allows it, the pictures are drawn in the game (`draw_in_game`, on by default). The monitor
alone never injects anything: without a capture through the hook or layer, the window is used. A topmost window makes Windows compose the game's picture, which costs FPS and latency;
drawing in the game does not. If the hook reports an error or draws nothing for 3 s while the game is in front, the window takes over and the hook is asked again after 10 s, three attempts in all.
- *Hand-over:* two pictures at most (BGRA, premultiplied, 8 MB together) in `Local\LatchMonitor-{pid}`, with a sequence number that is odd while they change, and the event
  `Local\LatchMonitorEvent-{pid}`, which also tells the engine that a hook is there. A thread of the hook uploads changed pictures; the thread that presents only draws one
  rectangle for each and never waits: whatever is not ready is left out of that frame. The pictures go when the engine ends.
- *D3D11* draws in a device context state of its own, *D3D12* with command lists of its own, each reused only after its fence, on the queue the swapchain was made with (read from the swapchain, else nothing is drawn), *OpenGL* in the game's context with the state
  restored (details below), *Vulkan* with command buffers of its own; the present then waits for them. Vulkan needs a swapchain that can be drawn on and a graphics queue.
- *A lost D3D12 device* must not be referred to, or the game cannot create another: a thread of the hook waits on a fence of the device (all go to `UINT64_MAX` when it is lost) and gives up pictures, capture and queue.
- *OpenGL in detail:* textures and framebuffers of the hook have names counted down from 0x7FFFFEFF where a game may choose names itself (every context that is not core). Where the pixel format says that a
  swap copies, what the pictures cover is put back after the swap. Nothing is drawn in contexts without error checks (`KHR_no_error`), while transform feedback runs, or while the game's program is deleted,
  failed to link again or has subroutine uniforms, because it could not be made the current one again unchanged.
- *Several swapchains:* only the largest counts and is drawn on; a new one of the same window (D3D) replaces it at once, one of the same size after three presents alone, any other after a second of silence.
- *A Present refused with `DXGI_ERROR_WAS_STILL_DRAWING`* is the same frame again: neither counted nor drawn on twice.
- *Window:* click-through, never active, topmost, alpha for each pixel. Hidden from other programs' captures unless `visible_to_capture`; what is drawn in the game cannot be hidden from them.

**Recordings do not contain it:** in the game it is drawn after the capture's copy, and Windows' capture of a game window does not see other windows. While Windows' capture runs (WGC, a display),
the monitor uses the window even if a hook from before is in the game. Exception: display captures with `visible_to_capture`.

**HDR.** The pictures have sRGB codes; shaders convert them for scRGB and HDR10 targets with white at Windows' SDR brightness of the display (203 nits for HDR10 if unknown). DXGI does not
tell whether 10 bits are HDR10, so the engine passes on what it found for the capture (s3 "HDR to SDR"); Vulkan names its colour space. sRGB targets are blended in codes like any other, in Vulkan
in linear light. OpenGL is always SDR (float back buffers are refused).

**Values.** Only what is on screen is measured: view and detail decide, once a second on a thread of its own with low priority. While the game is minimised or
another program on the same display is in front, nothing is measured, and the thread only looks every 2 s whether it is back.

| Value | Source |
|---|---|
| FPS, frame time (last second); average, 1 % and 0.1 % low (mean of the slowest frames, last 60 s); graph and longest frame (last 10 s) | present times, below. Gaps over 1 s are pauses; the statistics start anew when the game comes back to the front |
| GPU load, clock, temperature, power, VRAM | NVML, part of NVIDIA's driver; missing on other cards |
| VRAM of the game | the Windows graphics kernel (`D3DKMT`), else PDH; also tells which card the game uses |
| CPU load, busiest core | PDH "Processor Utility", as Task Manager |
| RAM, RAM of the game | `GlobalMemoryStatusEx`, private working set |
| DLSS | version of the loaded libraries; mode, preset, sizes and frame generation from detours in the game's `_nvngx.dll`, set only for "Full details" and not in Vulkan games. Real game: Red Dead Redemption 2 (D3D12, DLSS 2.2.10), mode and sizes right; preset and frame generation not seen in a game yet |

- *Frame ring:* hook and layer write the time of each present of the main swapchain into `Local\LatchFrames-{pid}` (4096 entries, API and size of the picture), apart from the capture's
  `SharedControl`. `wanted` says whether anybody reads: 0 = nothing is written, `WANTED_FRAMES`, or `WANTED_DLSS` for DLSS too. If the reader ends without clearing it, a thread of the hook does.
- *FPS without the hook* (`fps_without_hook`, off by default): present events of DXGI, D3D9 and the graphics kernel, 0.2 to 0.4 s late. Their streams are never added up, because the kernel
  sees the others' frames again. The session opens with the engine, because some anti-cheats block later ones, and has no events until a value is wanted.
- *The permission* is membership in the Windows group "Performance Log Users": one administrator prompt, then signing out and in. It lets every program of the user read event traces; the app says so. What
  runs elevated is Windows' own `net.exe`, never a program of Latch: Latch is installed where any program of the user can write, so a replaced file would get administrator rights. Latch takes the
  user out again only if it added them.

Checked: unit tests; scripts `monitor-check.ps1` (window, drawing in D3D11 and D3D12, a refused Present, indicators), `monitor-settings-check.ps1`, `gl-check.ps1` and `vulkan-check.ps1` (drawing in OpenGL and Vulkan).
Cost in a real game (Valheim D3D11, 4K, 2027-01-01, full detail): drawn in the game -0.4 % FPS for the bar and -1.0 % for the panel, no more while recording; as a window -1.1 %, in an earlier prototype up to -3.7 % and
about 3.8 ms more latency. Drawn in D3D12 in Red Dead Redemption 2 too (2027-01-02, cost not measured). Not tested: Vulkan and OpenGL in real games, DLSS frame generation.
