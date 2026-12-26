# wolf-web Architecture

`wolf-web` is a clean-slate, cross-version (**WOLF RPG Editor 2.x & 3.x**) Rust + WebAssembly runtime built for browsers and Retrom.

## 1. Architectural Principles

1. **Streaming, bounded VFS for `wasm32`**: Archives (`Data.wolf` or split `Data/*.wolf`) can exceed 700 MiB–1+ GiB. `wolf-vfs` reads only headers and directory metadata at mount time and seeks/decrypts requested members on demand through an abstract `RandomAccessSource` (`read_at(offset, buf)`), directly matching Retrom's `SharedArrayBuffer` on-demand Content I/O and bounded block cache.
2. **Unified 2.x + 3.x data model**: `wolf-data` normalizes version-specific disk layouts (WOLF 2.0x–2.3x uncompressed + CP932/GBK/Big5; WOLF 3.0x–3.5x LZ4-compressed + UTF-8) into a single strongly-typed AST (`GameConfig`, `Database`, `CommonEvent`, `TileSet`, `Map`, `Command`). Upper layers never branch on archive encryption or compression versions.
3. **Single-tier deterministic execution (`wolf-core`)**: Directly executes normalized `wolf-data` commands without a redundant intermediate IR compilation split. Zero OS filesystem, windowing, or GPU dependencies; compiles cleanly to `wasm32-unknown-unknown`.
4. **Strict data/rendering separation**: `wolf-core` owns game state, tweens, route motion, text reveal progress, and transitions, emitting a pure-data `RenderScene` draw list each frame. `wolf-render` consumes `RenderScene` via an instanced GPU 2D compositor (`wgpu` WebGPU/WebGL2) as the primary browser rendering path; `SoftwareRenderer` is intentionally positioned as the deterministic CPU test oracle, offscreen software capture / `screen_pixel_rgb` backend, and GPU-unavailable fallback (with in-place framebuffer & scratch-surface reuse across frames), not as a hot-path replacement for GPU compositing.
5. **Clean-room decompression & transparent licensing**: All DXArchive LZ/Huffman decompression is written clean-room from the bitstream specification. WolfCrypt cipher variants reference MIT-licensed UberWolf; selected WOLF 3.50 semantic rules reference MPL-2.0 `wolf-rs`.
6. **Engine generality**: No per-game whitelists, title checks, or hash-based workarounds. Version and encoding behavior is derived solely from binary headers, file structures, and explicit configuration.

## 2. Crate Graph

```text
wolf-vfs       RandomAccessSource + DXA v5/v6/v8 + WolfCrypt (2.01..3.5x) + WOLFX fonts
               + unified mount (single Data.wolf / split Data/*.wolf / loose / patch overlay)
  │
wolf-data      Version-normalized GameConfig / Database / CommonEvent / TileSet / Map / Command
  │            + CP932 / GBK / Big5 / UTF-8 encoding layer + raw LZ4 decompressor
  │
wolf-core      Pure deterministic WOLF VM, variable/DB engine, map/actor/route/trigger engine,
  │            picture/text/window/transition/audio state machines -> RenderScene DrawList
  │
  ├── wolf-media   Pure-Rust image (PNG/JPG/BMP/TGA), audio (symphonia + MIDI), fonts (TTF/TTC/WOLFX), mixer
  ├── wolf-render  GPU 2D compositor (wgpu WebGPU/WebGL2 + headless software snapshot backend for tests)
  ├── wolf-web     wasm-bindgen Retrom Web Worker + OffscreenCanvas + AudioWorklet + DOM input + SaveStore
  └── wolf-cli     Offline multi-game corpus analyzer, archive verifier, and headless regression runner
```

## 3. Milestones

- **Milestone 1 (Foundation & Corpus Closure)**: `wolf-vfs` + `wolf-data` + `wolf-cli` streaming decrypt & full binary parse across WOLF 2.0x, 2.1x, 2.2x, 2.3x, 3.1x, and 3.5x (including `.wolfx` fonts, split/single archives, loose overlays, CP932/GBK/Big5/UTF-8) + full opcode/media inventory report.
- **Milestone 2 (Core Engine & First Browser Playable Loop)**: `wolf-core` + `wolf-media` + `wolf-render` + `wolf-web` running both a WOLF 3.5x and a WOLF 2.x title end-to-end in Chrome with GPU 2D compositing, audio, input, and virtual `Save/`.
- **Milestone 3 (Complete Engine Parity & Multi-Game Closure)**: Built-in message (`101`) & choices (`102`), full picture/effect/text-reveal (`150`/`290`/`151`/`160..162`), full variable/query/DB/common-call (`121`/`122`/`124`/`210`/`250`/`300`), route/map/party (`130`/`201`/`242`/`270`/`280`/`281`), cross-slot save read/write (`220..222`), MP3/MIDI/video, Steam no-op stubs.
- **Milestone 4 (Retrom Product Integration & Release)**: Candidate build script, CI workflows, `retrom-runtime` Target/adapter + Content I/O (`ON_DEMAND_AND_PRELOAD`) + `GAME_SAVE` checkpointing, Retrom product Case verification.

## 4. Compatibility & Host Reference

See [`docs/compatibility.md`](compatibility.md) for the code-verified matrix of DXArchive / WolfCrypt / Pro / ChaCha20 / WOLFX containers, text encodings, media codecs, VM opcodes (`160`, `290`, `1000`, and intentional desktop-only stubs), `WLFWEB01` vs PC native `.sav` section coverage, and `wolf-host-v1` configuration & diagnostics APIs (also summarized in [`RETROM.md`](../RETROM.md)).
