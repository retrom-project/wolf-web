# Multi-Generation Corpus Regression & Performance Harness

`scripts/corpus_regression.py` (backed by `scripts/corpus_manifest.py` and `scripts/corpus_baseline.py`, pure Python stdlib) provides a reproducible, four-stage compatibility and performance regression harness spanning all WOLF RPG Editor 2.x and 3.x generations — with zero hardcoded host paths and a strict privacy allowlist on saved baseline snapshots.

---

## 1. Architecture & Four-Stage Pipeline

The runner executes in **two isolated phases** so headless CPU contention never skews browser GPU/WebGL2 frame-timing measurements:

1. **Phase 1 — Native `wolf-cli` stages** (concurrent across `--jobs`):
   - **Stage 1 (`--run-audit`, optional)**: `wolf-cli audit-game --json` collects static parse & format invariant failures.
   - **Stage 2 (always)**: `wolf-cli boot-game --json` executes headless boot, tick stepping, `StuckDetector`, all 10 Boot invariants (`--check-invariants`), PNG frame black/white pixel analysis, and per-stage `perf_metrics` (`vm_tick_us` percentiles, `vfs_decoded_bytes`, `peak_rss_bytes`, isolated `frame_dump_render_ms`).
   - **Stage 3 (`--run-stress`, optional)**: `wolf-cli stress-game --json` exercises cutscene input fuzzing, depth/collision checks, all 10 hard stress invariants, `picture_flickers`, and stress `perf_metrics` (always parsing JSON output even when `--check-invariants` returns a non-zero exit code).
2. **Phase 2 — Browser Canary stage (`--run-browser-canaries --candidate <dir>`, optional)**:
   - Runs **only after Phase 1 completes**, serially by default (`--browser-jobs 1`) for clean GPU/CPU isolation.
   - Targets manifest entries with `"browser_canary": true` via `node scripts/browser_smoke.mjs --candidate <dir> --game-path <path> --allow-compat-warnings --dump-diag-report <json>` (forwarding `--input-script` and `--encoding` overrides when set).
   - Consumes `wolf-browser-smoke-report/v1` (`coldStartToFirstFrameMs`, `loadProgress`, `viewportConfig`, and `wolf-diagnostic-report/v1` including `renderer.backend`, `audio.underrunCount`, and monotonic `video.peakResidentBytes`).

---

## 2. Generation Buckets & `wolf-corpus-manifest/v1`

`--init-manifest <out.json> --corpus-dir <dir>` scans `.zip` archives and unpacked game directories (matching `wolf-cli`'s ASCII case-insensitive layout markers: `Data.wolf`, `Data/BasicData.wolf`, `Data/*.wolf`, `Data/BasicData/Game.dat`, `BasicData/Game.dat`, `Game.dat`, `Game.exe`, `GamePro.exe`, stopping descent at matched game roots and skipping symlinks), runs `wolf-cli inspect-game --json`, and classifies every title into one of five orthogonal generation buckets (plus `Unknown`) and an orthogonal `HeavyMedia` cross-slice (`max_ogv_bytes > 2 MiB || has_midi`):

| Bucket | Coverage |
| --- | --- |
| `G1-Classic2x` | WOLF 2.01–2.225 / loose 2.x CP932 titles |
| `G2-MultiCJK2x` | WOLF 2.x localized GBK / Big5 / CP1252 titles |
| `G3-Early3x` | WOLF 3.00–3.14 and loose/unencrypted UTF-8 3.x titles |
| `G4-WolfCrypt35` | WOLF 3.31–3.50+ (`WolfCrypt` DXA v8) titles |
| `G5-ProChaCha` | WOLF Pro (`crypt_version >= 1000`) & ChaCha20 titles |
| `HeavyMedia` *(cross-slice)* | Any generation with MIDI or `> 2 MiB` OGV video assets |

### Collision-Proof `game_id` Rules

- Relative POSIX paths are Unicode NFC-normalized before SHA-256 hashing.
- Pure ASCII unique stems retain readable slugs (appending `-{sha256[:8]}` on collision across subdirectories).
- Non-ASCII / CJK / special-character stems derive `{ascii_prefix}_{sha256[:8]}` or `game_{sha256[:8]}`, ensuring pure-Japanese corpora produce 100% distinct, ASCII-safe, OS-stable IDs.
- `--anonymize-game-ids` replaces all stems with `g-{sha256[:12]}`.

### Manifest Record Schema (`wolf-corpus-manifest/v1`)

```json
{
  "schema_version": "wolf-corpus-manifest/v1",
  "generated_at_utc": "2026-01-01T00:00:00Z",
  "anonymized": false,
  "games": [
    {
      "game_id": "sample_game",
      "path": "sample_game.zip",
      "generation_bucket": "G4-WolfCrypt35",
      "has_heavy_media": false,
      "inferred_encoding": "utf8",
      "media_summary": {
        "has_midi": false,
        "ogv_count": 0,
        "max_ogv_bytes": 0,
        "wolfx_font_count": 0,
        "prebundled_native_sav_count": 0
      },
      "canary": true,
      "browser_canary": true,
      "dxa_key": null,
      "encoding_override": null,
      "input_script": null,
      "ticks": null,
      "expected_map_id": null,
      "waivers": {
        "allowed_logic_hazards": [],
        "allowed_invariants": [],
        "notes": ""
      }
    }
  ]
}
```

- **Path resolution**: All `path` entries MUST be relative (absolute paths and `..` traversal are rejected). At run time, paths resolve against `--corpus-dir` (if provided), else optional `corpus_root`, else the manifest file's directory.
- **Automatic & configurable canary selection**: By default, `--init-manifest` deterministically marks up to `1` representative game per present generation bucket (plus `1` `HeavyMedia` game if present and not already covered) as `"canary": true` and `"browser_canary": true` so `--tier canary` and `--run-browser-canaries` work immediately out of the box. Override via `--canary-per-bucket N` (pass `0` to leave all flags `false` for manual curation), `--browser-canary-per-bucket N`, `--canary-game <pattern>`, or `--browser-canary-game <pattern>`.
- **Override precedence**: `explicit CLI flag > manifest per-game override > default` (e.g. `--ticks`, `--input-script`, `--encoding`). Manifest `dxa_key` (`null`, `string`, or `string[]`) merges cleanly with CLI `--dxa-key`.
- **Waivers**: `allowed_logic_hazards` and `allowed_invariants` exempt known game bugs from CI gates and baseline compat diffs **without hiding raw counts** in reports or baselines.

---

## 3. Sanitized Baselines (`wolf-corpus-baseline/v1`) & Privacy Allowlist

`--save-baseline <path.json>` constructs the baseline JSON **exclusively through a field-by-field allowlist** in `scripts/corpus_baseline.py`:

- **Included**: `schema_version`, UTC timestamp, sanitized run options, generation-bucket summary table (`G1`–`G5`, `Unknown`, `HeavyMedia` pass rates & median/max P95 tick µs), and per-`game_id` typed counts/metrics (`boot_ok`, `completed_cleanly`, `audit_ok`, `audit_failures` count, map match booleans, `stuck_reports_count`, regex-validated code -> integer maps for `logic_hazard_counts` / `unwaived_logic_hazard_counts` / `missing_asset_counts`, all 10 `boot_invariant_counts`, `stress_ok`, all 10 `stress_hard_invariant_counts`, `stress_flickers`, allowlisted `blank_screen_warnings` kinds, `perf_metrics`, `stress_perf_metrics`, and allowlisted `browser_metrics`).
- **Strictly excluded**: Zero host filesystem paths, zero `corpus_dirs`, zero `frame_path`, zero diagnostic `sample` text, zero error strings/stack traces, zero URLs/origins, and zero free-form waiver `notes`.

---

## 4. Regression & CI Gates

### Baseline Diff Gates (`--baseline <baseline.json>`)

Subset runs (`--tier canary`, `--bucket <B>`, `--filter <sub >`, `--limit <N>`) compare only overlapping `game_id`s and list omitted baseline entries under `skipped_from_baseline` without erroring.

- **Compatibility Hard Regressions** *(exit code `1` by default, honoring explicit manifest `waivers`)*:
  - Previously passing `boot_ok` or `completed_cleanly` fails;
  - Explicit `expected_map_id` mismatches `active_map_id`;
  - `audit_failures` or `stuck_reports_count` increases;
  - Any unwaived `LogicHazard`, any of the 10 Boot invariants, or any of the 10 Stress hard invariants increases;
  - New `black_frame` / `white_frame` blank-screen warning added;
  - Browser renderer backend downgrades (`WebGPU (3) > WebGL2 (2) > Software2D (1)`; upgrades never fail) or browser SAB `audio_underrun_count` increases.
- **Performance & Memory Dual-Threshold Alerts (`PERF_REGRESSION`)** *(warning by default; exit code `1` only with `--fail-on-perf-regression`)*:
  - **`vm_tick_us.p95_us`**: triggers iff relative increase `> --perf-regression-pct` (default `25.0%`) **AND** absolute delta `> --perf-min-delta-us` (default `50` µs).
  - **`vfs_decoded_bytes` / `peak_rss_bytes` / `browser.video.peakResidentBytes`**: triggers iff relative increase `> --mem-regression-pct` (default `20.0%`) **AND** absolute delta `> --mem-min-delta-bytes` (default `1048576` = `1 MiB`).

### Absolute CI Gates

`--min-boot-rate`, `--max-logic-hazards`, `--max-missing-assets` / `--fail-on-missing-assets`, `--max-frame-warnings`, `--max-invariant-violations`, `--max-stress-violations`, `--max-stress-flickers`, `--max-stuck-games`, `--max-audit-failures`, and `--max-timeouts`.

---

## 5. Local Operator Workflow

```bash
# 1. Initialize a portable multi-generation manifest from a local corpus
#    (auto-marks 1 representative canary + browser_canary per present generation bucket;
#     customize with --canary-per-bucket N / --browser-canary-per-bucket N / --canary-game <pat>)
python3 -B scripts/corpus_regression.py \
  --init-manifest /tmp/corpus-manifest.json \
  --corpus-dir /path/to/wolf-corpus \
  --recursive

# 2. Capture a full sanitized baseline (audit + boot + stress + browser canaries)
python3 -B scripts/corpus_regression.py \
  --manifest /tmp/corpus-manifest.json \
  --corpus-dir /path/to/wolf-corpus \
  --output-dir /tmp/corpus-run \
  --check-invariants --run-audit --run-stress \
  --run-browser-canaries --candidate /tmp/wolf-candidate \
  --save-baseline /tmp/corpus-baseline.json

# 3. Fast canary subset regression diff against the saved baseline
python3 -B scripts/corpus_regression.py \
  --manifest /tmp/corpus-manifest.json \
  --corpus-dir /path/to/wolf-corpus \
  --tier canary \
  --output-dir /tmp/corpus-canary-run \
  --check-invariants --run-audit --run-stress \
  --baseline /tmp/corpus-baseline.json \
  --fail-on-perf-regression
```
