# wolf-web

Clean-slate, cross-version (**WOLF RPG Editor 2.x & 3.x**) Rust + WebAssembly runtime for browsers and Retrom.

## Design Goals

- **Streaming, bounded VFS (`wolf-vfs`)**: On-demand `Read + Seek` access over loose directories, single `Data.wolf` archives, split `Data/*.wolf` archives, patch overlays, and `WOLFX` encrypted fonts — never materializing multi-hundred-MB archives wholly into `wasm32` memory.
- **Multi-version data layer (`wolf-data`)**: Unified AST and data structures spanning WOLF 2.0x–2.3x (uncompressed, CP932 / GBK / Big5) and WOLF 3.0x–3.5x (LZ4-compressed, UTF-8).
- **Platform-agnostic deterministic core (`wolf-core`)**: Pure Rust VM, map/actor/route engine, picture/text/audio state machines outputting a data-only `RenderScene` draw list.
- **Pure-Rust media & fonts (`wolf-media`)**: PNG/JPEG/BMP/TGA decoding, OGG/MP3/WAV/MIDI audio, and pure-Rust font rasterization supporting game-bundled `.ttf`/`.ttc`/`.wolfx` fonts plus OFL CJK fallback.
- **GPU 2D compositor (`wolf-render`)**: Instanced 2D WebGPU / WebGL2 rendering consuming `RenderScene`.
- **Retrom browser host & CLI (`wolf-web`, `wolf-cli`)**: Web Worker + `SharedArrayBuffer` on-demand Content I/O, `OffscreenCanvas`, `AudioWorklet`, custom DOM text input overlay, virtual `Save/` store, plus offline corpus analysis CLI.

## Documentation

- [Architecture (`docs/architecture.md`)](docs/architecture.md): crate dependency graph, streaming VFS/rendering boundaries, and milestone overview.
- [Compatibility Matrix & Host Reference (`docs/compatibility.md`)](docs/compatibility.md): code-verified archive/cipher/encoding/media/opcode/save support tables and `wolf-host-v1` configuration & diagnostics reference.
- [Corpus Regression & Performance Harness (`docs/corpus-regression.md`)](docs/corpus-regression.md): multi-generation manifest schema, 4-stage native/browser runner, privacy-allowlisted baselines, and dual-threshold diff gates.
- [Retrom Integration (`RETROM.md`)](RETROM.md): `wolf-host-v1` browser packaging, Content I/O contract, and reproducible candidate/release builds.

## License

Licensed under the **Mozilla Public License Version 2.0** (`LICENSE`). See `THIRD_PARTY_NOTICES.md` for algorithm provenance and third-party attributions.
