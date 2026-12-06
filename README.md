# wolf-web

Clean-slate, cross-version (**WOLF RPG Editor 2.x & 3.x**) Rust + WebAssembly runtime for browsers and Retrom.

## Design Goals

- **Streaming, bounded VFS (`wolf-vfs`)**: On-demand `Read + Seek` access over loose directories, single `Data.wolf` archives, split `Data/*.wolf` archives, patch overlays, and `WOLFX` encrypted fonts — never materializing multi-hundred-MB archives wholly into `wasm32` memory.
- **Multi-version data layer (`wolf-data`)**: Unified AST and data structures spanning WOLF 2.0x–2.3x (uncompressed, CP932 / GBK / Big5) and WOLF 3.0x–3.5x (LZ4-compressed, UTF-8).
- **Platform-agnostic deterministic core (`wolf-core`)**: Pure Rust VM, map/actor/route engine, picture/text/audio state machines outputting a data-only `RenderScene` draw list.
- **Pure-Rust media & fonts (`wolf-media`)**: PNG/JPEG/BMP/TGA decoding, OGG/MP3/WAV/MIDI audio, and pure-Rust font rasterization supporting game-bundled `.ttf`/`.ttc`/`.wolfx` fonts plus OFL CJK fallback.
- **GPU 2D compositor (`wolf-render`)**: Instanced 2D WebGPU / WebGL2 rendering consuming `RenderScene`.
- **Retrom browser host & CLI (`wolf-web`, `wolf-cli`)**: Web Worker + `SharedArrayBuffer` on-demand Content I/O, `OffscreenCanvas`, `AudioWorklet`, custom DOM text input overlay, virtual `Save/` store, plus offline corpus analysis CLI.

## License

Licensed under the **Mozilla Public License Version 2.0** (`LICENSE`). See `THIRD_PARTY_NOTICES.md` for algorithm provenance and third-party attributions.
