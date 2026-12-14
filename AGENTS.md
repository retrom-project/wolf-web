# wolf-web Agent Guide

## Engineering Principles

1. **Engine & format generality only**: Never add per-game whitelists, title/directory/hash checks, or game-specific workarounds. All version differences must be driven by verified binary headers, structural metadata, format specs, or explicit configuration.
2. **WASM-first core purity**: `wolf-vfs`, `wolf-data`, `wolf-core`, and `wolf-media` must compile cleanly to `wasm32-unknown-unknown` with zero desktop windowing, OS filesystem assumptions, or native Win32/macOS/Linux API calls in core logic.
3. **Bounded streaming I/O**: Never load an entire multi-hundred-MB `.wolf` archive into RAM in production paths. Parse archive metadata once, then seek and decrypt requested members on demand with explicit size budgets.
4. **Separation of simulation and rendering**: `wolf-core` owns game state, tweens, layout, and timing and emits pure-data `RenderScene` draw lists; it never performs full-frame CPU pixel compositing in the hot path.
5. **Strict vs Compat execution modes**: Support both `Strict` mode (for corpus auditing and regression tests — faults on unknown opcodes/flags with full source context) and `Compat` mode (structured diagnostics + safe degradation for non-fatal unimplemented features).
6. **License hygiene**: Keep every algorithm cleanly licensed under MPL-2.0 or compatible permissive terms. Never copy unlicensed third-party code (such as unlicensed DXLib C++ sources); implement documented compression/archive formats clean-room and record all attributions in `THIRD_PARTY_NOTICES.md`.
7. **No third-party game assets in Git**: Game files, archives, BIOSes, and extracted corpora stay outside the repository.
8. **Code quality, modularity, and test separation**: Keep every Rust production file ≤ 1,000 lines and every test file ≤ 1,500 lines; place unit tests in sibling `tests.rs` or `tests/` modules rather than inline `#[cfg(test)] mod tests { ... }` blocks; satisfy `cargo fmt --all -- --check`, `python3 -B scripts/check_rust_quality.py`, and workspace Clippy (`-D warnings` on both native and `wasm32-unknown-unknown`) without bypassing complexity or safety lints in production code.
