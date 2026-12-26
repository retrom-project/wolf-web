# Retrom Browser Integration (`wolf-web`)

`wolf-web` is an original, clean-slate MPL-2.0 Rust + WebAssembly runtime for **WOLF RPG Editor 2.x & 3.x** games (`sourceKind: "original"`, `coreId: "wolf_web"`, `adapterAbi: "wolf-host-v1"`).
Authoritative repository metadata, ABI identifier, tag rules, and distribution assets are declared in `retrom-fork.json`.

## Architecture

- **`crates/wolf-web`** compiles `wolf-vfs`, `wolf-data`, `wolf-core`, `wolf-media`, and `wolf-render` to `wasm32-unknown-unknown` with `wasm-bindgen 0.2.130` (`#![forbid(unsafe_code)]`, zero OS/Win32/`std::fs` dependencies).
- **Content I/O (On-Demand + Preload)**: Game files arrive through Retrom's bounded Content I/O interface inside a dedicated Web Worker using `SharedArrayBuffer` + `Atomics.wait` (or Retrom direct `SYNC_WORKER` channels) backed by a shared 16 MiB (64 KiB block) LRU cache. Multi-hundred-MB `.wolf` archives are never materialized wholesale in `ON_DEMAND` mode.
- **Patch Overlay & `.retrom/` Boundary**: Unselected `.retrom/` metadata paths are excluded from the game VFS; active `overlayRoots` mount above base package files in priority order, and `overlayFontPath` pins to font slot `0` ahead of `Game.dat`'s primary font and the generic OFL fallback font.
- **Rendering**: Negotiates `WebGPU -> WebGL2 (wgpu/webgl) -> OffscreenCanvas 2D / SoftwareRenderer` inside the Worker without locking the real canvas during probe failures. Steady-state browser gameplay runs on the `wgpu` instanced GPU 2D compositor; `SoftwareRenderer` serves strictly as the deterministic pixel-exact test oracle, `screen_pixel_rgb` / offscreen software snapshot path, and last-resort CPU fallback when neither WebGPU nor WebGL2 is available (reusing its output & map-filter framebuffers across frames to avoid per-frame RGBA heap churn).
- **Audio**: Pure-Rust OGG Vorbis (with `LOOPSTART`/`LOOPLENGTH`), MP3, WAV (PCM + IMA-ADPCM + `smpl` loop), and General MIDI (`rustysynth`) mixed in a stereo `f32` `SoftwareMixer` streaming directly to `audio-worklet.mjs` (`wolf-output`). `soundfont.sf2` (`TimGM6mb.sf2`, GPL-2.0 independent data file) is strictly lazy-loaded via `loadSoundfont()` (or `soundfontURL`) on first `.mid`/`.midi` playback; non-MIDI games incur zero SoundFont network fetches or memory allocations.
- **Input & Dialogs**: Keyboard (`DIK_*`), pointer, and Standard Gamepad API (strictly single-button single-target: D-pad `12..=15` + left stick -> 4-way/8-way movement; face/shoulder/system buttons `0..=11` -> WOLF pad buttons `301..=312`, zero dual-mapping). In-game `122` text input uses a self-drawn DOM overlay bundled into `wolf.mjs` (never browser `alert`/`confirm`/`prompt`).
- **`GAME_SAVE` Persistence**: Virtual `Save/` files export as uncompressed canonical JSON (`wolf-save-files` v1, `{ snapshot: { format: "wolf-save-files", version: 1, scope, files }, revision, screenshotUnchanged }`) for single-layer gzip wrapping by `retrom-runtime`. Settings-only files (`System.sav`, `CommonData.sav`, etc.) never fake gameplay progress.

## `wolf-host-v1` Browser ABI

`wolf.mjs` registers `globalThis.retromWolf = Object.freeze({ abi, create })` and exposes the named exports `abi` (`"wolf-host-v1"`), `create`, `isOggTheoraBuffer`, `DIAGNOSTIC_REPORT_SCHEMA_VERSION`, `applyGamepadHaptics`, `createAudioUnlocker`, `createCanvasCursorController`, `createDiagnosticsHud`, `createPointerMoveCoalescer`, `createVirtualKeyOverlay`, `mapClientPointToLogical`, `mapStandardGamepad`, `mapStandardGamepadSources`, `matchesHudShortcut`, `mergeConnectedGamepads`, `mergeConnectedGamepadsSources`, `parseHudShortcut`, `probeBrowserCapabilities`, and `sanitizeDiagnosticReport`. In the source tree, `platform/web/wolf.mjs` and `platform/web/wolf-worker.mjs` import pure-ESM helpers under `platform/web/host/` (`asset-loader.mjs`, `audio-host.mjs`, `diagnostic-report.mjs`, `diagnostics-hud.mjs`, `gamepad-mapper.mjs`, `input-controller.mjs`, `viewport-manager.mjs`, `virtual-keys.mjs`), `platform/web/dialogs.mjs`, and `platform/web/worker/` (`sab-content-io.mjs`, `audio-ring-pump.mjs`, `host-command-dispatch.mjs`, `asset-bootstrap.mjs`, `telemetry.mjs`) for direct HTTP serving and unit testing; `scripts/build_retrom_candidate.py` deterministically inlines them (along with `ogv-worker.mjs` and `wolf_web.js`) so packaged `wolf.mjs` and `wolf-worker.mjs` in `wolf-web.tar.gz` remain self-contained ESM bundles with zero relative imports for `blob:` URL loading in `retrom-runtime`.

- **Required `create(config)` fields**: `canvas`, `files: [{ path, sizeBytes }]`, `readFile(path, offset, length)`
- **Asset URLs / lazy SoundFont**: `wasmURL` (`wolf_bg.wasm`), `workerURL` (`wolf-worker.mjs`), `fontURL` (`font.ttf`), `audioWorkletURL` (`audio-worklet.mjs`), plus optional lazy MIDI loader `loadSoundfont: () => Promise<Uint8Array>` (preferred in `retrom-runtime` for verified Content I/O) or `soundfontURL` (`soundfont.sf2`)
- **Options**: `identity`, `restore`, `textEncoding` (`"auto" | "shift-jis" | "gbk" | "utf-8"`), `executionMode` (`"compat" | "strict"`), `renderer` (`"auto" | "webgpu" | "webgl2" | "software2d"`), `assetCache` (`"auto" | "off"`), `assetCacheVersion`, `scalingMode` (`"fit" | "integer" | "stretch"`), `maxDevicePixelRatio`, `lockLandscapeOnFullscreen`, `debugHud`, `debugHudShortcut`, `overlayRoots`, `overlayFontPath`, `syncClientURL`, `openSyncGroup` (see [`docs/compatibility.md`](docs/compatibility.md#4-wolf-host-v1-configuration--diagnostics-reference) for full specifications and privacy allowlist guarantees)
- **Callbacks**: `onSize(width, height)`, `onExit()`, `onFailure(error)`, `onDiagnostic(diag)`, `onLoadProgress({ phase, asset, loadedBytes, totalBytes })`
- **Returned session**: `frames()`, `status()`, `size()`, `backend()`, `fontLoaded()`, `fallbackFontLoaded()`, `soundfontLoaded()`, `ogvDecoderLoaded()`, `export()`, `exportNativeSave(options?)`, `acknowledge(revision)`, `screenshot()`, `pause()`, `resume()`, `volume(value)`, `onStuck(listener)`, `enterFullscreen()`, `exitFullscreen()`, `toggleFullscreen()`, `isFullscreen()`, `setDebugHudVisible(visible)`, `isDebugHudVisible()`, `exportDiagnosticReport()`, `close()`

For the complete code-verified archive, cipher, encoding, media, opcode, and `WLFWEB01`/native `.sav` support matrix, see [`docs/compatibility.md`](docs/compatibility.md).

## Reproducible Candidate & Corresponding Source Build

```sh
# Build a deterministic candidate directory containing:
#   wolf-web.tar.gz, wolf-web-LICENSE.txt, retrom-core-candidate.json
.github/rpg-runtime/build-candidate.sh /absolute/empty/output

# Verify bit-identical reproducibility across two clean builds and produce wolf-web-release.json:
.github/rpg-runtime/build-candidate.sh /tmp/wolf-cand-1
.github/rpg-runtime/build-candidate.sh /tmp/wolf-cand-2
python3 scripts/build_retrom_release.py \
  --first /tmp/wolf-cand-1 \
  --second /tmp/wolf-cand-2 \
  --tag v0.1.0-rc.1 \
  --output /tmp/wolf-release
python3 scripts/build_retrom_release.py --verify /tmp/wolf-release
```

### Corresponding Source Rebuild (MPL-2.0)

`wolf-web.tar.gz` includes `wolf-source.tar.gz` (containing the complete workspace sources, `Cargo.toml`, `Cargo.lock`, build scripts, and `.retrom-source.json`), `LICENSE`, `FONT-OFL.txt`, and `THIRD-PARTY-NOTICES.md`. To rebuild from the corresponding source archive, extract `wolf-source.tar.gz` and run `.github/rpg-runtime/build-candidate.sh /absolute/empty/output` with Rust + `wasm32-unknown-unknown`, `wasm-bindgen 0.2.130`, Python 3, and Node 24.
