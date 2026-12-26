# wolf-web Compatibility Matrix & Host Reference

This document is a **code-verified** compatibility matrix and `wolf-host-v1` host reference for `wolf-web` (targeting **WOLF RPG Editor 2.x & 3.x** across `wolf-vfs`, `wolf-data`, `wolf-core`, `wolf-media`, `wolf-ogv`, `wolf-render`, `wolf-web`, and `platform/web/`).

> **v0.7 Baseline Note**: Entries marked *(v0.7)* reflect the released v0.7 feature set (Batch A compat/save hardening, Batch B streaming OGV demux, Batch C host loader/viewport/mobile UX, and Batch D.1/D.2 Diagnostics HUD & sanitized report).

---

## 1. Archives, Encryption, Fonts & Encodings

### 1.1 Archive Containers & Cipher Generations (`wolf-vfs`)

All archive profiles stream on demand through `RandomAccessSource` (`read_at(offset, buf)`) with strict resource budgets (`32 MiB` metadata, `256 MiB` member, `4 GiB` total decoded, `100,000` entries, `64` directory depth) and never materialize whole multi-hundred-MB `.wolf` containers in `wasm32` memory.

| Container / Generation | Binary Profile / `crypt_version` | Encryption & Compression | Status |
| --- | --- | --- | --- |
| Loose `Data/` directory | `WolfVersionHint::Loose` | Plain files; supports base + prioritized patch `overlayRoots` | Supported |
| DXA v3 / v4 / v5 (WOLF 2.01 / 2.10) | `ArchiveProfile::DxaV5` | 12-byte classic cyclic XOR (`wolf-v2.01`, `wolf-v2.10`, or custom `extra_classic_keys`); DXA LZ | Supported |
| DXA v6 (WOLF 2.20) | `ArchiveProfile::DxaV6` | 12-byte classic cyclic XOR (`wolf-v2.20`); DXA LZ | Supported |
| DXA v8 Unencrypted | `ArchiveProfile::DxaV8Plain` (`flags & 0x0001`) | None; DXA LZ / DXA Huffman / segmented edge Huffman | Supported |
| DXA v8 Standard Key7 (WOLF 2.225–2.38, 3.00, 3.14) | `ArchiveProfile::DxaV8Key7` (`0x0000`, `0x012C`, `0x013A`) | 7-byte even/odd IEEE CRC-32 keystream + cyclic XOR; DXA LZ / Huffman | Supported |
| DXA v8 WolfCrypt (WOLF 3.31 / 3.50+) | `ArchiveProfile::DxaV8WolfCrypt` (`0x014B`, `0x015E`) | Header address obfuscation + 768-byte WolfCrypt XOR + custom AES-128-CTR with random-access block seek; DXA LZ / Huffman | Supported |
| DXA v8 WOLF Pro | `ArchiveProfile::DxaV8WolfCrypt` (`crypt_version >= 1000`) | 4-byte Pro key derived from `GameFile.wolf` / legacy `GameFile.data` (`derive_pro_dxarc_key`, MT19937 + `WolfProRngData` + `WolfAes`) or explicit `pro_key` | Supported |
| DXA v8 ChaCha20 | `ArchiveProfile::DxaV8ChaCha20` (`0x0064`, custom `0x00C8`) | `WolfChaCha20` stream cipher (`WOLF_CHACHA20_V1_KEY/NONCE` or custom `chacha_key`) | Supported |
| Split `Data/*.wolf` + single `Data.wolf` | Unified `WolfVfs` mount | Case-insensitive normalized lookup; patch overlays mount above base files; unselected `.retrom/` metadata excluded | Supported |
| Inner `BasicData/*.dat` / `.mps` / `.project` | `unprotect_basic_data`, `unprotect_map_data`, `unprotect_database_project` | WOLF 1.x/2.x stride obfuscation, Pro v1, Pro v3.3, Pro v3.5 (`WolfSha512` + `WolfAes`), 62-byte guidelines notice stripping, raw LZ4 (WOLF 3.x) | Supported |
| `WOLFX` encrypted assets (`.ttf.wolfx`, audio, images) | `WOLFX` magic (`wolfx.rs`) | FNV-1a + 64-byte static blob + 256-byte LCG decryption with SFNT table/checksum verification for fonts | Supported |

### 1.2 Text Encodings (`wolf-data/src/encoding.rs`)

| Encoding | `TextEncoding` Variant | Detection / Scope | Status |
| --- | --- | --- | --- |
| UTF-8 | `TextEncoding::Utf8` | Default whenever binary header byte is `0x55` (`'U'`, WOLF 3.x); migrates stray CP932 strings cleanly on UTF-8 error | Supported |
| Shift-JIS / Windows-31J (CP932) | `TextEncoding::Cp932` | WOLF 2.x default; JIS-L1 kanji + halfwidth katakana weighting and CP932-dominant project harmonization (`harmonize_legacy_cjk`) | Supported |
| Simplified Chinese (GBK) | `TextEncoding::Gbk` | Explicit config or automatic fallback/project harmonization (`encoding_rs::GBK`) | Supported |
| Traditional Chinese (Big5) | `TextEncoding::Big5` | Explicit config or automatic fallback/project harmonization (`encoding_rs::BIG5`) | Supported |
| Windows-1252 (Western European) | `TextEncoding::Cp1252` | Explicit config or tightened Case-1/Case-2 heuristic (rejects asset paths & WOLF script tokens, requires English punctuation/contraction context) | Supported |
| UTF-16LE / UTF-16BE | `decode_text_document` | BOM-detected external text/CSV files read by `op=122` / `op=251` / `op=256` | Supported |
| Korean (CP949 / EUC-KR) | — | Not implemented in `wolf-data::TextEncoding`; non-UTF-8 Korean titles fall back to UTF-8 / legacy MBCS heuristics (UTF-8 WOLF 3.x Korean projects work normally via UTF-8) | Not supported |

### 1.3 Media, Video & Font Formats (`wolf-media`, `wolf-ogv`)

| Category | Formats / Features | Notes | Status |
| --- | --- | --- | --- |
| Images | PNG, JPEG, BMP, TGA, GIF | Signature-driven decoding; PNG & JPEG encoding for `screenshot()` and `op=1000 sub=0/4` | Supported |
| Audio | OGG Vorbis, Ogg Opus, FLAC, MP4/M4A (AAC/ALAC/MP3/Opus), ADTS AAC, MP3, WAV (PCM & IMA-ADPCM) | Streaming `AudioStream` with `LOOPSTART`/`LOOPLENGTH` & WAV `smpl` loops, 4096-frame loop-head hot cache, bounded sparse seek anchor table, stereo `f32` `SoftwareMixer` | Supported |
| MIDI | Standard MIDI (`.mid`/`.midi`, `MThd`) | Pure-Rust `RustySynthMidi` (`rustysynth`) with strictly lazy-loaded `TimGM6mb.sf2` via `loadSoundfont()` / `soundfontURL` | Supported |
| Video | Ogg Theora + Vorbis (`.ogv`) | Lazy-loaded `wolf-ogv.wasm` dedicated decode worker (`ogv-worker.mjs`) with 256 MiB global memory quota; streaming chunked demux for large `.ogv` *(v0.7 Batch B)*; HTML5 `<video>` fallback for browser-native containers (e.g. MP4/WebM); proprietary `.wmv`/legacy `.avi` emit non-fatal `UNSUPPORTED_VIDEO_CODEC` | Supported (`.ogv` + browser codecs) |
| Fonts | TrueType (`.ttf`), OpenType (`.otf`), TrueType Collection (`.ttc`), encrypted `.wolfx` | 5 WOLF slots (`SysS[62..=65, 67]`), `overlayFontPath` pinned to slot `0`, unbound secondary `Slot(N >= 1)` falls back to host/OFL fallback font, circular outlines & bounded glyph LRU cache | Supported |

---

## 2. Core Opcodes, Visual Transitions, Media & Pro Extensions

### 2.1 Core VM Opcode Families (`crates/wolf-core/src/vm/`)

| Opcode(s) | Function | Notes | Status |
| --- | --- | --- | --- |
| `0`, `99`, `103`, `106`, `107`, `141`, `212`, `499`, `10001` | Comments, no-ops, labels, debug message (`106` no-op outside `test_play`) | Direct AST execution without intermediate IR | Supported |
| `101`, `102`, `104`, `105` | Built-in Message (`101`), Choice (`102`), force-stop choice/message (`104`/`105`) | Rich-text reveal, `\!`, `\font[N]`, inline icons/images, mouse hover choice selection (`Sys[73]`) | Supported |
| `111`, `112`, `170`, `171`, `176`, `179`, `401`, `402`, `420`, `421`, `498` | Numeric/string branches, finite/infinite loops, break (`171`), continue (`176`) | Unpaired `171`/`176` outside loops execute as clean PC+1 no-ops matching `GamePro.exe` | Supported |
| `121`, `122`, `124` | Numeric math (`121`), string/file/special queries & IME text input (`122`), system/actor/pic/audio queries (`124`) | `122` interactive text input uses bundled DOM overlay (`dialogs.mjs`, honoring `canCancel`); virtual `Save/` dirs & `<<GET_DIRECTORY_EXIST>>` | Supported |
| `123`, `125`, `126` | Keyboard/mouse/pad/touch input wait & poll (`123`), simulated input (`125`), input policy locks (`126`) | Full `InputPolicy` persistence on `sver >= 141` | Supported |
| `130`, `201`, `202`, `230`, `231`, `240`–`242`, `270`, `280`, `281` | Map transfer (`130`), move routes (`201`/`202`), move-during-event (`230`/`231`), chip/tileset/tile ops (`240`–`242`), party graphics (`270`), map shake (`280`), camera lock/scroll (`281`) | Multi-fiber scheduler (`Main`, `ParallelMapEvent`, `ParallelCommon`) with `50,000` instructions/tick global budget | Supported |
| `140` | BGM / BGS / SE play, fade, stop, preload, release | Multi-channel BGS (`Sys[99]`), live `Sys[93..=98]` pan/volume/pitch sync | Supported |
| `150`, `151` | Picture show/move/erase/text/nine-slice/shapes/gradients/video/`<XY_IMAGE>`/`<SCREENSHOT>` (`150`), screen tone & flash (`151`) | Dynamic RGBA, `<CUT/...>`, negative mirror scale, free-deform, z-priority | Supported |
| `172`, `173`, `174`, `175`, `177`, `178`, `180`, `210`, `211`, `213`, `300`, `1002` | Return, erase event, return to title, exit game, pause/resume non-pic, wait ticks, CE call/reserve/dynamic label jump, force-abort main | Call depth `128`, loop depth `64`, max fibers `256` | Supported |
| `220`, `221`, `222` | Save/Load (`220`), cross-slot variable read (`221`), cross-slot variable write (`222`) | Full `WLFWEB01` + PC native `.sav` import & copy-on-write upgrade (see §3) | Supported |
| `250`, `251`, `252`, `255`, `256`, `257` | DB read/write (`250`), DB CSV import/export (`251`), CDB row ops (`252`), XY array read/write (`255`), XY CSV (`256`), XY copy/clear (`257`) | Sparse static `System`/`User` DB overlays; virtual `SaveStore` + VFS CSV lookup | Supported |

### 2.2 Screen Transitions (`op=160` / `161` / `162`, `picture/transitions.rs`)

| Mode / Opcode | Behavior | Status |
| --- | --- | --- |
| `160 kind = -1` | Crossfade between `161` captured screen and newly rendered frame over `duration` ticks (honors `gate` bit `0x10000`) | Supported |
| `160 kind = -2` | Keep current transition `kind` and `mask_path`, updating only `duration` and `gate` | Supported |
| `160 kind >= 0` | SystemDB type 11 rule/mask image wipe; in `Compat` mode, missing mask image degrades to crossfade (`MISSING_TRANSITION_MASK`, `AssetMissing`) | Supported |
| `161` / `162` | Prepare screen capture (`161`) and start transition (`162`, yields with `Retry` if a transition is already active) | Supported |
| `130` transfer modes `1` / `2` | Mode `1`: crossfade/mask transition; Mode `2`: 2-phase fade-out-to-black / fade-in-from-black | Supported |

### 2.3 Extended Effects (`op=290`, `picture/effects_290.rs` & `scene/commands.rs`)

| Target (`flags & 0x0F`) | Implemented Submodes | Status |
| --- | --- | --- |
| `0`: Picture Effects (`mode 0..=28`) | `0` Flash, `1` Color Tone, `2` Offset, `3` Shake/Swing, `4` Zoom, `5`/`6` Auto-Blink & Auto-Flash, `7` Scale Pulse, `8..=10` Pattern Anim (once/loop/ping-pong), `11` Local Rot/Scale Offset, `12` Scale Multiplier, `13` Additive Rotation, `14` Additive Opacity, `15`/`16` Copy/Move Picture ID, `17` 1-Shot Blink, `18` Video Play/Speed/Pause, `19` Video Seek ms, `20` Video Volume %, `21`/`22` HSB Relative/Absolute Filter, `23` Gaussian Blur (`0..=16`), `24` Color Invert, `25` Reset Non-Conversion Effects, `26` Level Correction, `27` Reset Conversion Filters, `28` Draw Priority — all with delay-queue support | Supported |
| `1`: Character Effects | All 23 native forms: `0x01` Flash, `0x11` Shake, `0x21` Auto-Blink/Tone, `0x31` Auto-Flash, `0x41` Opacity Offset Tween, `0x51` Forced Cell, `0x61` Height Offset, `0x71` Collision-Checked Pixel Move, `0x81` Force Walk Anim, `0x91` Direction, `0xA1` Step Anim, `0xB1` Walk Anim, `0xC1` Direction Fix, `0xD1` Through, `0xE1` Above Player, `0xF1` Move Speed, `0x101` Move Frequency, `0x111` Anim Speed, `0x121` Step Width, `0x131` Standing Pattern, `0x321` Change CharaChip, `0x331` Overlay CharaChip Layer, `0x341` Attach Picture to Actor (`-1..=2` + `ignore_map_zoom`) | Supported |
| `2`: Map / Screen Effects | `0x02` Scene Zoom, `0xA2` Reset All HSB/Blur Filters, `0xB2`/`0xC2`/`0xD2` Map-Only (pre-UI) HSB Relative/Absolute & Gaussian Blur, `0x102`/`0x112`/`0x122` Full-Screen (post-UI) HSB Relative/Absolute & Gaussian Blur | Supported |
| `3`: Screen Mask (`mode 0..=10`) | `0` Reset picture masks & buffer, `1`/`2` Picture mask enable/disable, `3` Clear mask, `4` Fill mask, `5`/`6` AND/OR mask image (`origin` top-left/centered), `7`/`8` Actor mask enable/disable, `9`/`10` Map tile layer mask enable/disable | Supported |

### 2.4 WOLF Pro Extensions (`op=1000`, `vm/opcodes_pro.rs`) & Intentional Desktop-Only Stubs

| Opcode / Submode | Capability | Browser Behavior & Rationale | Status |
| --- | --- | --- | --- |
| `1000 sub=0` / `sub=4` | Capture framebuffer JPEG (`q=85`, default `Save/ScreenShot.jpg`) / PNG (default `Save/ScreenShot.png`) | Encoded in Rust (`wolf-media`) and written to virtual `SaveStore` with auto-mkdir; max 4/tick (`PRO_1000_SCREENSHOT_LIMIT`); blocks `Data/` & `BasicData/` | Supported |
| `1000 sub=1` | Create directory (`mkdir`) | Recorded in `WorldState::virtual_dirs` and visible to `<<GET_DIRECTORY_EXIST>>`; blocks protected game paths | Supported |
| `1000 sub=2` / `sub=3` | Copy file (`sub=2`) / Delete file (`sub=3`) | Backed by virtual `SaveStore` (with VFS read fallback on copy); rejects `Data/` & `BasicData/` writes per `GamePro.exe` | Supported |
| `1000 sub=5` | Processing-stop wait (`処理停止ウェイト`, ms) | Accumulated into `pending_pro_freeze_ms` (clamped `0..=60_000` ms) | Supported |
| `1000 sub=9` | Gamepad vibration (`power`, `duration_ms`) | Emits `HapticCommand::{Rumble, Stop}` to Web Gamepad `vibrationActuator.playEffect("dual-rumble", ...)` / `.reset()`; silently skipped only if browser/pad lacks `vibrationActuator` | Supported |
| `1000 sub=6` | Desktop executable restart / `.exe` relaunch | **Intentionally stubbed**: emits `OPTIONAL_EXTERNAL_OPCODE` (`Cosmetic` in `Compat`, fault in `Strict`); browsers cannot spawn OS processes | Safe stub (by design) |
| `1000 sub=7`, `sub=8` | Dynamic `.wolfx` archive hot-load / unload | **Intentionally stubbed**: emits `OPTIONAL_EXTERNAL_OPCODE` (`Cosmetic` in `Compat`); static `.wolfx` assets inside mounted VFS are decrypted automatically | Safe stub (by design) |
| `260` | WinINet HTTP file download | **Intentionally stubbed (offline fast-fail)**: writes `Sys[48] = -1`, `Sys[43] = 0`, `Sys[44] = 0` and emits `OPTIONAL_EXTERNAL_OPCODE` so wait loops on `Sys[48] == 0` exit on tick 1 without hanging | Safe stub (by design) |
| `1001` | Steam API / desktop Pro extensions | **Intentionally stubbed**: emits `OPTIONAL_EXTERNAL_OPCODE` (`Cosmetic` in `Compat`) | Safe stub (by design) |
| `4` | External DLL / Win32 plugin call | **Intentionally stubbed**: emits `OPTIONAL_EXTERNAL_OPCODE` (`Cosmetic` in `Compat`); no native Win32 DLL/registry execution in browser sandbox | Safe stub (by design) |

### 2.5 Compat-Mode Risk Grading (`vm/compat_degrade.rs`)

In `ExecutionMode::Compat`, recoverable faults are graded into three `CompatDegradeRisk` tiers (`Strict` mode faults immediately on any error):

- **`Cosmetic`**: `OPTIONAL_EXTERNAL_OPCODE`, `UNSUPPORTED_290_SUBMODE`, `UNSUPPORTED_MAP_EFFECT_MODE`, `UNSUPPORTED_TRANSITION_KIND`, picture/audio/rich-text argument/limit degradation.
- **`AssetMissing`**: Pure visual/audio/font/mask missing-asset codes (`MISSING_PICTURE_ASSET`, `MISSING_AUDIO_ASSET`, `MISSING_SCENE_IMAGE`, `MISSING_TRANSITION_MASK`, `MISSING_FONT`, `MISSING_INLINE_ICON`, `MISSING_INLINE_IMAGE`, `NATIVE_SAV_MISSING_PICTURE_ASSET`, `WORLD_MISSING_MEDIA_ASSET`, `WOLF_VIDEO_NOT_FOUND`), emitted for direct asset lookups and `WorldError::Host(HostError::NotFound)` on pure media opcodes (`101`, `102`, `140`, `150`, `151`, `160..=162`, `280`, `290`).
- **`LogicHazard`** *(fed into `StuckDetector` recent-events ring buffer)*: Missing script/data/persistence targets (`MISSING_PROGRAM`, `MISSING_COMMON_EVENT`, `MISSING_MAP_EVENT_PAGE`, `IMPORT_DATABASE_MISSING_CSV`, `XY_256_MISSING_CSV`, `PRO_1000_COPY_MISSING_SOURCE`, `SAVE_SLOT_MISSING`, `MISSING_SAVE_STORE`, `MISSING_TILE_BUFFER`), `WorldError::Host(HostError::NotFound)` on data/CSV/file/script/map/save opcodes (`122`, `130`, `210`, `220..=222`, `241`, `250..=252`, `255..=257`, `300`, `1000`, etc.) *(v0.7 A.2)*, and all unenumerated structural/arithmetic/route/party faults.

---

## 3. Save System Reference (`wolf-core/src/save*` & `native_sav*`)

### 3.1 `WLFWEB01` Snapshots vs PC Native `.sav`

| Property | `WLFWEB01` Snapshot (`save.rs`) | PC Native `.sav` (`native_sav/`) |
| --- | --- | --- |
| Wire Format | `b"WLFWEB01\x01"` + RFC 1950 zlib-compressed JSON (also decodes legacy uncompressed `WLFWEB01{...}`); hard `64 MiB` inflate/encode budget | WOLF 2.x/3.x encrypted binary with `0x19` start & EOF markers and `sub_998350` checksum |
| Encryption / Compression Modes | Zlib level 3 (wrapped externally in single-layer gzip by `retrom-runtime` `GAME_SAVE`) | Mode `0x00` (2.x MSVC LCG), `0x01` (MT19937 raw), `0x02` (3.31+ MT19937 + LZ4), `0x03` (3.5+ 20-byte swap + MT19937 + LZ4); header byte 6 = `0x55` (UTF-8) or `0x00` (legacy MBCS) |
| Schema Versions | `SAVE_FORMAT_VERSION = 1` | Bidirectional across `sver 100..=160+` (default export `sver = 158`, mode `0x03`) |
| Static DB Overhead | Sparse `System`/`User` dirty-table overlays hydrated against frozen boot baseline | Mutable `CDataBase` (Sec 7) only; `.project` metadata preserved from boot baseline |
| `Sys[127]` Tile Omission | Honored (`scene.tiles = None` when `Sys[127] != 0`) | Honored (`skip_tiles = Sys[127] != 0`) |
| `op=222` Variable-Patch Shells | Marked `variable_patch_only: true`; rejected by `op=220` load and excluded from `has_progress` | Playable PC `.sav` slots upgrade via copy-on-write into full loadable snapshots; mapless (`map_id == -1`) files remain variable-only |

### 3.2 PC Native `.sav` Section Coverage (`crates/wolf-core/src/native_sav/`)

| Section | Contents | Import / Export Fidelity & Documented Fallbacks |
| --- | --- | --- |
| Header & Crypto (`crypto.rs`) | Title, `sver`, UTF-8/MBCS flag, mode `0x00..=0x03`, checksum, `0x19` markers | **Lossless roundtrip** across all 4 encryption modes and UTF-8 / legacy encodings (CP932/GBK/Big5/CP1252). |
| Section 1 (`sections.rs`) | Numeric & string XY Arrays (`xy_arrays_num`, `xy_arrays_str`) | **Lossless roundtrip**. |
| Section 2 (`sections.rs`, `sections_chara.rs`) | Active `map_id`, quarter-logical-pixel camera (`logical_px * 4`), tileset `tile_flags`, tile buffer, map events (`Chara` + `sver >= 158` `erase_fade` `[-1, -1]` for live map events / `[0, 0]` for hero/followers + `sver >= 140` `(standing_frame, page_base_direction)` + `sver >= 150` dynamic clone overrides + `sver >= 156` event name overrides + active/saved move routes + v115..v157 effects/overlays/shadow/attachments), scene zoom tween & `sver >= 114` `extra_words` | **Lossless roundtrip** for all modeled map/event/route state. Shorter `tile_flags` copies the overlapping prefix and emits `NATIVE_SAV_TILE_FLAGS_LENGTH_MISMATCH`; mismatched tile buffer emits `NATIVE_SAV_TILE_BUFFER_LENGTH_MISMATCH`. |
| Section 3 (`sections.rs`, `export_sections.rs`) | `Sys[]` (including `Sys[21..=23]` & `Sys[138]`), `SysS[26,27,30,31,60,62..65,67]`, `v101` `key_assigns` <-> `Sys[52..=57]` + `SysS[1..=6]`, `screen_tone`, `v110` `map_draw_enabled` (`[CSystem+0xafd]`), `scroll_lock_mask` (`[CSystem+0x998]`), BGM/BGS SDB indices (`-1`/`-3`), `v137` 28-int HSB/blur `NativeScreenFilters` + `Sys[139]`, `v141` 272B `InputPolicy`, `v142` `Sys[146]`, `v108`/`v147` BGM/BGS + stereo pan (`Sys[93..=94]`) + `Sys[99]` + `Sys[150]` | **Lossless roundtrip**. Map parallax overrides (`SysS[30]` / `Sys[66..=68]`) preserved against map defaults; pre-v141 saves default `InputPolicy` to all-enabled. Legacy v119 unused skin slots and transient message-frame caches are skipped. |
| Section 4 (`sections.rs`) | Globals (`V[]`, `S[]`), common self-vars (`CSelf`), per-map event self-vars (`EvSelf`) | **Lossless roundtrip** (including zeroed active-map `EvSelf` values). |
| Section 5 (`sections.rs`, `sections_chara.rs`) | Hero `Chara` (incl. extended v115..v157 effects, overlays, routes, `290 0x341` attachments), party followers, caterpillar/party flags, tile trail & pixel trail | **Lossless roundtrip**. |
| Section 6 (`sections_pic.rs`, `import_pic.rs`, `picture/native_{io,export}.rs`) | Pictures (image, dynamic text with compiled binary rich-text packets, nine-slice, procedural shapes with `v118` `shape_meta`, gradients, video state, `<XY_IMAGE>`/`<XYN_IMAGE>` with `special_source_kind == 3`), all `op=290` tweens/swing (`cur_x`/`cur_y`)/color/pattern anim/conversion filters/free-deform/draw priority/delay queues, `screen_mask_ops` | **Lossless roundtrip** for all modeled picture types & effects. `<SCREENSHOT>` (`1`) and `<MAP_SCREENSHOT>` (`2`) slots are deleted on import and omitted on export, matching native `GamePro.exe` (`0x98c8d5..0x98c8ef`, which never stores framebuffer pixels in `.sav`). Missing/malformed/unsupported picture entries emit structured warnings (`NATIVE_SAV_MISSING_PICTURE_ASSET`, `NATIVE_SAV_INVALID_PICTURE_SPEC`, `NATIVE_SAV_TEXT_PICTURE_LAYOUT_FAILED`, `NATIVE_SAV_UNSUPPORTED_PICTURE_TYPE`). |
| Section 7 (`sections.rs`, `native_sav.rs`) | Mutable Database (`CDataBase` / CDB) | **Lossless roundtrip** preserving `.project` metadata from boot baseline (empty CDB seeds default mutable tables). *(v0.7 A.1)* `decode_native_sav_with_diagnostics` propagates `NATIVE_SAV_CDB_OVERLAY_FALLBACK` (`Warning`) when template overlay merge falls back to raw load, and propagates `NATIVE_SAV_CDB_LOAD_FAILED` (`Error`) across `import.rs`, `op=220` (`TickOutput.diagnostics` & `load_from_save_slot_with_assets`), `op=221` (uncached & `SaveReadCache`), and `op=222` (`SaveStore` & VFS COW) instead of silently dropping errors. |
| Section 8 (`sections.rs`) | Replay stream (`flag == 0` normal; `flag == 1` `CReplay` input + `0xFA`/`0xFB` RNG seed stream) | **Lossless roundtrip**. |

### 3.3 Mid-Event Native `.sav` Export & `mid_event_lossy_warning`

PC WOLF `Game.exe` `.sav` binaries have **no section for active VM call stacks or blocking mid-event waits** — native `op=220` Load always clears live event fibers (`Vm::clear_for_game_load`) and restarts map auto/parallel events cleanly. Consequently, exporting a live browser `EngineSnapshot` to PC native `.sav` while an event is in progress cannot preserve the suspended script stack for PC `Game.exe`.

`EngineSnapshot::has_active_mid_event_stack(&self) -> bool` (`crates/wolf-core/src/save.rs`) distinguishes clean vs lossy export points:

- **Returns `false` (non-lossy)**:
  - Idle map top-level loop (no active foreground `Main` fiber and no blocking mid-event wait; background `ParallelCommon`/`ParallelMapEvent` loops in `Ready`/`Ticks`/`Retry` respawn naturally on load).
  - Native `op=220` save trigger point (pending `SaveRequest::Save` or committed `op=220` `Main` fiber yielded on `FiberWait::Retry` without an active transition gate).
- **Returns `true` (`mid_event_lossy_warning = true`)**:
  - Any live fiber suspended on a blocking mid-event wait (`Message`, `Choice`, `TextInput`, `Input`, `MoveRoute`, `MoveRouteActor`, `CameraScroll`).
  - Any live foreground `Main` fiber with a non-empty call stack (e.g. mid-cutscene `Ready`/`Ticks` wait, nested Common Event stack, or transition-gated `Retry`).

`export_snapshot_to_native_sav_with_metadata` returns `NativeSavExportResult { bytes, mid_event_lossy_warning }`, surfaced in `wolf-web` via `WebHostBridge::{has_active_mid_event_stack, default_native_sav_export_options, export_native_sav, export_native_sav_payload, export_native_sav_with_request}`, `WolfWebSession::{has_active_mid_event_stack, export_native_sav_json, export_native_sav_with_options_json}`, and the browser session method `await session.exportNativeSave(options?)` (`{ bytes: Uint8Array, data: string, byteLength: number, midEventLossyWarning: boolean, filename: string }`). Passing `{ slot }` or `{ path }` converts a stored `WLFWEB01` slot (including legacy snapshots lacking `vm.config.test_play`) or returns an already-native `.sav` slot with `midEventLossyWarning: false`, while inferring WOLF 2.x vs 3.x encoding/schema defaults from the booted game.

---

## 4. `wolf-host-v1` Configuration & Diagnostics Reference

`platform/web/wolf.mjs` registers `globalThis.retromWolf = Object.freeze({ abi, create })` and exposes the named exports `abi` (`"wolf-host-v1"`), `create`, `isOggTheoraBuffer`, `DIAGNOSTIC_REPORT_SCHEMA_VERSION`, `applyGamepadHaptics`, `createAudioUnlocker`, `createCanvasCursorController`, `createDiagnosticsHud`, `createPointerMoveCoalescer`, `createVirtualKeyOverlay`, `mapClientPointToLogical`, `mapStandardGamepad`, `mapStandardGamepadSources`, `matchesHudShortcut`, `mergeConnectedGamepads`, `mergeConnectedGamepadsSources`, `parseHudShortcut`, `probeBrowserCapabilities`, and `sanitizeDiagnosticReport`.

### 4.1 `create(config)` Options

| Option | Type / Values | Default | Availability & Behavior |
| --- | --- | --- | --- |
| `canvas` | `HTMLCanvasElement` | *(required)* | Target canvas transferred to `OffscreenCanvas` in the worker |
| `files` | `Array<{ path: string, sizeBytes: number }>` | *(required)* | Package & overlay file manifest |
| `readFile` | `(path, offset, length) => Promise<Uint8Array>` | *(required)* | On-demand bounded Content I/O range reader |
| `wasmURL`, `workerURL`, `audioWorkletURL`, `fontURL`, `soundfontURL` | `string` | — | Core/asset URLs; `loadFont` / `loadSoundfont` / `loadOgvDecoder` async callbacks take precedence when provided by `retrom-runtime` |
| `identity`, `restore` | `string` / `object` | — | Game identity scope & restored `GAME_SAVE` (`wolf-save-files` v1) snapshot |
| `textEncoding` | `"auto" \| "shift-jis" \| "gbk" \| "utf-8"` | `"auto"` | Legacy text encoding override |
| `executionMode` | `"compat" \| "strict"` | `"compat"` | Fault tolerance vs strict audit mode |
| `renderer` | `"auto" \| "webgpu" \| "webgl2" \| "software2d"` | `"auto"` | GPU compositor preference with automatic `WebGPU -> WebGL2 -> Software2D` fallback and `Device Lost` auto-recovery |
| `overlayRoots`, `overlayFontPath` | `string[]` / `string` | `[]` / `null` | Patch overlay directories and slot-0 pinned font |
| `syncClientURL`, `openSyncGroup`, `sabTimeoutMs`, `sabWaitSliceMs` | `string` / `function` / `number` | — | Direct `SYNC_WORKER` Content I/O transport & SAB wait tuning |
| `onSize`, `onExit`, `onFailure` | callbacks | — | Lifecycle callbacks |
| `assetCache` *(v0.7)* | `"auto" \| "off"` | `"auto"` | Enables Cache API persistence for static heavy assets (`wolf_bg.wasm`, `wolf-ogv.wasm`, SoundFont, fallback font); silently falls back to `fetch` when `caches` is absent or throws (`SecurityError`/`QuotaExceededError`) |
| `assetCacheVersion` *(v0.7)* | `string` | optional | Explicit cache key version tag (combined with asset URL / response `ETag` freshness validation) |
| `onLoadProgress` *(v0.7)* | `({ phase, asset, loadedBytes, totalBytes }) => void` | optional | Reports download/init progress via `ReadableStream` chunk counting (graceful fallback when `response.body` or `Content-Length` is absent) |
| `scalingMode` *(v0.7)* | `"fit" \| "integer" \| "stretch"` | `"fit"` | Canvas presentation scaling; `"integer"` picks the largest positive integer scale factor centered with `image-rendering: pixelated` (automatically falling back to `"fit"` when viewport < native size), keeping mouse & touch pointer mapping exact in all modes (omitting `scalingMode` preserves host canvas styling outside fullscreen) |
| `maxDevicePixelRatio` *(v0.7)* | `number` (`> 0`) | unclamped | Caps `window.devicePixelRatio` (e.g. `2.0` on mobile) for backing buffer & resize sizing |
| `lockLandscapeOnFullscreen` *(v0.7)* | `boolean` | `false` | Calls `screen.orientation?.lock?.("landscape")` upon entering fullscreen and unlocks on exit, safely ignoring `NotSupportedError` / `SecurityError` / missing API |
| `fullscreenTarget` *(v0.7)* | `HTMLElement` | `canvas.parentElement \|\| canvas` | Target element requested for Fullscreen API / CSS pseudo-fullscreen fallback |
| `onLayout` *(v0.7)* | `(layout) => void` | optional | Notified when effective DPR, scaling mode, or backing buffer dimensions change |
| `debugHud` *(v0.7)* | `boolean` | `false` | Enables the on-demand lightweight Diagnostics HUD overlay (`0` HUD DOM nodes and `0` worker telemetry pushes when hidden) |
| `debugHudShortcut` *(v0.7)* | `string \| null \| false` | `null` (disabled) | Optional keyboard shortcut toggling the Diagnostics HUD overlay (e.g. `"Ctrl+Shift+D"`, `"F9"`; `null` / `false` disables shortcut) |

### 4.2 Returned Session Controller Methods

- **Stable v1 methods**: `frames()`, `status()`, `size()`, `backend()`, `fontLoaded()`, `fallbackFontLoaded()`, `soundfontLoaded()`, `ogvDecoderLoaded()`, `export()`, `exportNativeSave(options?)`, `acknowledge(revision)`, `screenshot()`, `pause()`, `resume()`, `volume(value)`, `onStuck(listener)`, `close()`.
- **Fullscreen API *(v0.7 Batch C)***:
  - `enterFullscreen()` / `exitFullscreen()` / `toggleFullscreen()` / `isFullscreen()` — uses standard Fullscreen API with automatic viewport-filling CSS pseudo-fullscreen fallback when element fullscreen is unavailable (e.g. iOS Safari / embedded mobile WebViews), plus safe-area-inset (`env(safe-area-inset-*)`) padding on virtual keys and input dialogs.
- **Diagnostics HUD & Sanitized Report *(v0.7 Batch D.1/D.2)***:
  - `setDebugHudVisible(visible: boolean)` / `isDebugHudVisible(): boolean` — programmatically toggles/queries the zero-overhead on-demand HUD (rolling FPS & avg/P95 tick+render ms, active backend `"WebGPU" | "WebGL2" | "Software2D"` & `deviceRecoveryCount`, GPU texture cache & dynamic atlas utilization & baked filter cache hit rate, SAB audio ring fill/underruns & SoundFont status, OGV active streams & resident bytes, graded Compat counts, `StuckDetector` state, and game binary metadata, plus **"Copy JSON"** and **"Download JSON"** actions).
  - `await session.exportDiagnosticReport()` — works whether the HUD is hidden or visible and returns a `wolf-diagnostic-report/v1` JSON object constructed strictly through an explicit field-by-field allowlist:
    - **Included (`wolf-diagnostic-report/v1`)**: `schemaVersion`, `generatedAt` (ISO-8601 UTC), `runtime` (`wolfWebVersion`, `abi`, `frames`, `targetFps`, `viewport`, `renderScale`), `renderer` (`backend`, `deviceRecoveryCount`, `textureCache`, `textureAtlas`, `bakedFilterCache`), `performance` (`fps`, `avgFrameMs`, `p95FrameMs`, `sampleCount`), `audio` (`ringFillFrames`, `ringCapacityFrames`, `ringFillRatio`, `underrunCount`, `soundfontStatus`), `video` (`activeStreams`, `residentBytes`), `compat` (`cosmetic`, `assetMissing`, `logicHazard`, up to `20` deduplicated `recent` entries with allowlisted `{ code, severity, risk, opcode?, count }` only), `stuckDetector` (numeric wait-stack / tick counters & severity enum only), `gameMetadata` (`binaryHeaderVersion`, `behaviorVersion`, `wolfGeneration`, `isUtf8`, `hadGuidelinesNotice`, `archiveFormat`, `encryptionProfiles`, `archiveCount`, `hasWolfxFiles`, `inferredEncoding`), and `capabilities` (boolean feature flags + numeric hints only).
    - **Excluded (strict privacy allowlist guarantee)**: zero free-form game titles/dialogue, zero `op=122` player text input, zero save variable values or raw save payloads, zero host OS filesystem paths (`/home/...`, `/Users/...`, `C:\...`, `file://...`), zero URLs/query strings, zero cookies/auth headers/Bearer tokens, and zero raw User-Agent strings.

> See also [Corpus Regression & Performance Harness (`docs/corpus-regression.md`)](corpus-regression.md) for the offline multi-generation manifest, 4-stage regression pipeline, and baseline diff gates.
