#!/usr/bin/env python3
"""Reusable multi-generation corpus regression runner for `wolf-web` (`wolf-cli` + browser canaries).

Supports both portable `--manifest <wolf-corpus-manifest/v1>` files (initialized via
`--init-manifest`) and direct `--corpus-dir` discovery (zero hardcoded host paths).
Executes a 4-stage pipeline:
  1. Optional static audit (`wolf-cli audit-game --json`)
  2. Headless boot & invariant/frame/perf run (`wolf-cli boot-game --json`)
  3. Optional headless stress run (`wolf-cli stress-game --json`)
  4. Optional Phase-2 serial browser canary run (`node scripts/browser_smoke.mjs`)

Emits structured JSON + Markdown summaries, privacy-allowlisted `wolf-corpus-baseline/v1`
snapshots (`--save-baseline`), and compatibility + dual-threshold performance/memory diff
gates (`--baseline`).
"""

from __future__ import annotations

import argparse
import concurrent.futures
from dataclasses import dataclass
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import time
from typing import Any
import zlib

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

from corpus_baseline import (  # noqa: E402
    BOOT_INVARIANT_KEYS,
    DEFAULT_MEM_MIN_DELTA_BYTES,
    DEFAULT_MEM_REGRESSION_PCT,
    DEFAULT_PERF_MIN_DELTA_US,
    DEFAULT_PERF_REGRESSION_PCT,
    STRESS_HARD_INVARIANT_KEYS,
    build_sanitized_baseline,
    compute_bucket_summary,
    diff_against_baseline,
    load_baseline,
    render_baseline_diff_markdown,
    render_bucket_summary_markdown,
    sanitize_browser_metrics,
    sanitize_perf_metrics,
)
from corpus_manifest import (  # noqa: E402
    GameWaivers,
    ManifestGame,
    VALID_BUCKET_FILTERS,
    VALID_TIERS,
    compute_game_id,
    default_media_summary,
    discover_targets,
    init_manifest,
    is_game_directory,
    load_and_filter_manifest,
    normalize_encoding_name,
)

SCHEMA_VERSION = 2
DEFAULT_TICKS = 300
DEFAULT_ENTER_GAMEPLAY_TICKS = 1800

# Diagnostic codes classified as `CompatDegradeRisk::LogicHazard` in
# `crates/wolf-core/src/vm/compat_degrade.rs` (`classify_compat_opcode_error` &
# `classify_fault_risk`), plus database write/OOB degradation warnings from `world/`.
LOGIC_HAZARD_CODES = frozenset(
    {
        # `classify_compat_opcode_error` (`LogicHazard` variants)
        "MISSING_PROGRAM",
        "MISSING_COMMON_EVENT",
        "INVALID_SCENE_COMMAND",
        "UNKNOWN_SCENE_ACTOR",
        "MISSING_TILE_BUFFER",
        "INVALID_SCENE_CONFIG",
        "SCENE_WORLD_DEGRADED",
        "SCENE_COMPAT_DEGRADED",
        "INVALID_SAVE_COMMAND",
        "INVALID_SAVE_TARGET",
        "SAVE_SLOT_MISSING",
        "CORRUPT_SAVE_SNAPSHOT",
        "MISSING_SAVE_STORE",
        "SAVE_COMPAT_DEGRADED",
        "WORLD_COMPAT_DEGRADED",
        "ARITHMETIC_COMPAT_DEGRADED",
        # Direct `Vm::handle_fault` / `VmError::StrictFault` (`classify_fault_risk` -> `LogicHazard`)
        "UNSUPPORTED_OPCODE",
        "UNSUPPORTED_111_OPERATOR",
        "UNSUPPORTED_112_OPERATOR",
        "UNSUPPORTED_122_QUERY",
        "UNSUPPORTED_123_DEVICE",
        "UNSUPPORTED_125_DEVICE",
        "UNSUPPORTED_SAVE_MODE",
        "UNSUPPORTED_DB_COMMAND",
        "UNSUPPORTED_ROUTE_OPCODE",
        "UNSUPPORTED_PARTY_MODE",
        "MISSING_MAP_EVENT_PAGE",
        "IMPORT_DATABASE_MISSING_CSV",
        "XY_256_MISSING_CSV",
        "PRO_1000_COPY_MISSING_SOURCE",
        "ILLEGAL_122_PATH",
        "ILLEGAL_FILE_PATH",
        "INVALID_111",
        "INVALID_112",
        "INVALID_121",
        "INVALID_123",
        "INVALID_124",
        "INVALID_CALL",
        "INVALID_220_TARGET",
        "INVALID_221_TARGET",
        "INVALID_222_TARGET",
        "UNKNOWN_ERASE_EVENT",
        "UNRESOLVED_LABEL",
        "STRUCTURAL_BLOCK_ERROR",
        # Database write / OOB degradation warnings (`world/` & `vm/opcodes_world.rs`)
        "DB_122_WRITE_DEGRADED",
        "DB_COMPAT_DEGRADED",
        "DB_WRITE_DEGRADED",
        "DB_250_LITERAL_DST",
        "DB_250_OOB_READ",
        "DB_250_OOB_WRITE",
        "DB_250_READONLY_BANK",
        "DB_250_WRITE_OOB",
        "DB_252_OOB_OP",
        "OP122_QUERY_DEGRADED",
    }
)

# Diagnostic codes indicating missing runtime assets (`AssetMissing` in
# `crates/wolf-core/src/vm/compat_degrade.rs`), surfaced explicitly in JSON/Markdown
# and enforceable via `--max-missing-assets`.
ASSET_MISSING_CODES = frozenset(
    {
        "MISSING_SCENE_IMAGE",
        "MISSING_PICTURE_ASSET",
        "MISSING_AUDIO_ASSET",
        "MISSING_TRANSITION_MASK",
        "MISSING_FONT",
        "MISSING_INLINE_ICON",
        "MISSING_INLINE_IMAGE",
        "NATIVE_SAV_MISSING_PICTURE_ASSET",
        "WORLD_MISSING_MEDIA_ASSET",
        "WOLF_VIDEO_NOT_FOUND",
    }
)

DIAG_KEY_RE = re.compile(r"^\[([A-Za-z0-9_]+)\]\s*(.*)$")
HAZARD_DETAIL_CODE_RE = re.compile(r"\b([A-Z][A-Z0-9_]{2,})\b")

GAME_DIR_MARKERS = (
    "Data/BasicData/Game.dat",
    "Data/BasicData.wolf",
    "Data.wolf",
    "BasicData/Game.dat",
    "Game.dat",
    "Game.exe",
    "GamePro.exe",
)


@dataclass(frozen=True)
class FramePixelStats:
    width: int
    height: int
    total_pixels: int
    black_pixels: int
    white_pixels: int
    non_black_pixels: int
    black_ratio: float
    white_ratio: float
    non_black_ratio: float
    sampled_unique_colors: int


def _paeth_predictor(a: int, b: int, c: int) -> int:
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def decode_png_rgb_rows(png_bytes: bytes) -> tuple[int, int, int, list[bytes]]:
    """Pure-stdlib 8-bit PNG decoder returning `(width, height, color_type, raw_rows)`.

    Supports color types 0 (Gray), 2 (RGB), 4 (Gray+Alpha), and 6 (RGBA) with
    non-interlaced scanlines and all 5 PNG filter modes.
    """
    if len(png_bytes) < 8 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError("invalid PNG signature")

    pos = 8
    width = 0
    height = 0
    bit_depth = 0
    color_type = 0
    interlace = 0
    idat_chunks: list[bytes] = []

    while pos + 12 <= len(png_bytes):
        length = struct.unpack_from(">I", png_bytes, pos)[0]
        chunk_type = png_bytes[pos + 4 : pos + 8]
        data_start = pos + 8
        data_end = data_start + length
        if data_end + 4 > len(png_bytes):
            raise ValueError(f"truncated PNG chunk {chunk_type!r}")
        data = png_bytes[data_start:data_end]
        pos = data_end + 4

        if chunk_type == b"IHDR":
            width, height, bit_depth, color_type, _comp, _filt, interlace = struct.unpack(
                ">IIBBBBB", data
            )
        elif chunk_type == b"IDAT":
            idat_chunks.append(data)
        elif chunk_type == b"IEND":
            break

    if width == 0 or height == 0:
        raise ValueError("PNG missing IHDR or zero dimensions")
    if bit_depth != 8 or interlace != 0:
        raise ValueError(f"unsupported PNG bit_depth={bit_depth} interlace={interlace}")

    channels_map = {0: 1, 2: 3, 4: 2, 6: 4}
    if color_type not in channels_map:
        raise ValueError(f"unsupported PNG color_type={color_type}")
    bpp = channels_map[color_type]
    stride = width * bpp

    raw = zlib.decompress(b"".join(idat_chunks))
    expected_len = height * (1 + stride)
    if len(raw) < expected_len:
        raise ValueError(f"truncated PNG IDAT payload ({len(raw)} < {expected_len})")

    rows: list[bytes] = []
    prev = bytearray(stride)
    offset = 0
    for _ in range(height):
        filt = raw[offset]
        offset += 1
        cur = bytearray(raw[offset : offset + stride])
        offset += stride

        if filt == 0:
            pass
        elif filt == 1:
            for i in range(bpp, stride):
                cur[i] = (cur[i] + cur[i - bpp]) & 0xFF
        elif filt == 2:
            for i in range(stride):
                cur[i] = (cur[i] + prev[i]) & 0xFF
        elif filt == 3:
            for i in range(stride):
                left = cur[i - bpp] if i >= bpp else 0
                cur[i] = (cur[i] + ((left + prev[i]) >> 1)) & 0xFF
        elif filt == 4:
            for i in range(stride):
                a = cur[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                cur[i] = (cur[i] + _paeth_predictor(a, b, c)) & 0xFF
        else:
            raise ValueError(f"unsupported PNG scanline filter {filt}")

        rows.append(bytes(cur))
        prev = cur

    return width, height, color_type, rows


def analyze_png_frame(png_path: Path) -> FramePixelStats:
    """Computes black/white/non-black pixel ratios from a dumped PNG frame."""
    width, height, color_type, rows = decode_png_rgb_rows(png_path.read_bytes())
    total_pixels = width * height
    black_pixels = 0
    white_pixels = 0
    non_black_pixels = 0
    sampled_colors: set[tuple[int, int, int]] = set()
    step_y = max(1, height // 32)
    step_x = max(1, width // 32)

    for y, row in enumerate(rows):
        sample_row = (y % step_y) == 0
        if color_type == 6:  # RGBA
            for x in range(width):
                base = x * 4
                r, g, b = row[base], row[base + 1], row[base + 2]
                if r <= 5 and g <= 5 and b <= 5:
                    black_pixels += 1
                if r >= 250 and g >= 250 and b >= 250:
                    white_pixels += 1
                if r != 0 or g != 0 or b != 0:
                    non_black_pixels += 1
                if sample_row and (x % step_x) == 0 and len(sampled_colors) < 64:
                    sampled_colors.add((r, g, b))
        elif color_type == 2:  # RGB
            for x in range(width):
                base = x * 3
                r, g, b = row[base], row[base + 1], row[base + 2]
                if r <= 5 and g <= 5 and b <= 5:
                    black_pixels += 1
                if r >= 250 and g >= 250 and b >= 250:
                    white_pixels += 1
                if r != 0 or g != 0 or b != 0:
                    non_black_pixels += 1
                if sample_row and (x % step_x) == 0 and len(sampled_colors) < 64:
                    sampled_colors.add((r, g, b))
        else:  # Gray (0) or Gray+Alpha (4)
            step = 1 if color_type == 0 else 2
            for x in range(width):
                v = row[x * step]
                if v <= 5:
                    black_pixels += 1
                if v >= 250:
                    white_pixels += 1
                if v != 0:
                    non_black_pixels += 1
                if sample_row and (x % step_x) == 0 and len(sampled_colors) < 64:
                    sampled_colors.add((v, v, v))

    denom = max(1, total_pixels)
    return FramePixelStats(
        width=width,
        height=height,
        total_pixels=total_pixels,
        black_pixels=black_pixels,
        white_pixels=white_pixels,
        non_black_pixels=non_black_pixels,
        black_ratio=black_pixels / denom,
        white_ratio=white_pixels / denom,
        non_black_ratio=non_black_pixels / denom,
        sampled_unique_colors=len(sampled_colors),
    )


def parse_diag_key(key: str) -> tuple[str, str]:
    m = DIAG_KEY_RE.match(key.strip())
    if m:
        return m.group(1), m.group(2)
    return "UNKNOWN", key.strip()


def is_logic_hazard_code(code: str) -> bool:
    return code in LOGIC_HAZARD_CODES or code.endswith("_LOGIC_HAZARD")


def is_missing_asset_code(code: str) -> bool:
    upper = code.upper()
    return upper in ASSET_MISSING_CODES or (
        upper.startswith("MISSING_") and upper not in LOGIC_HAZARD_CODES
    )


def is_unsupported_code(code: str) -> bool:
    return "UNSUPPORTED" in code.upper()


def discover_games(
    corpus_dirs: list[Path],
    recursive: bool = False,
    dedupe_by_name: bool = False,
    name_filter: str | None = None,
) -> list[Path]:
    """Discovers `.zip` archives and unpacked WOLF game directories deterministically."""
    found: list[Path] = []
    seen_real: set[Path] = set()
    seen_names: set[str] = set()

    for root in corpus_dirs:
        for candidate in discover_targets(root, recursive=recursive):
            real = candidate.resolve()
            if real in seen_real:
                continue
            if name_filter and name_filter.lower() not in candidate.name.lower():
                continue
            if dedupe_by_name:
                norm_name = candidate.name.lower()
                if norm_name in seen_names:
                    continue
                seen_names.add(norm_name)
            seen_real.add(real)
            found.append(candidate)

    found.sort(key=lambda p: (p.name.lower(), p.as_posix()))
    return found


def resolve_wolf_cli(explicit: str | None, build: bool) -> Path:
    repo_root = Path(__file__).resolve().parent.parent
    if explicit:
        p = Path(explicit)
        if not p.is_file():
            raise FileNotFoundError(f"--wolf-cli not found: {p}")
        return p

    if build:
        subprocess.run(
            ["cargo", "build", "--release", "-p", "wolf-cli"],
            cwd=repo_root,
            check=True,
        )

    candidates: list[Path] = []
    env_bin = os.environ.get("WOLF_CLI_BIN")
    if env_bin:
        candidates.append(Path(env_bin))
    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target:
        candidates.append(Path(cargo_target) / "release" / "wolf-cli")
        candidates.append(Path(cargo_target) / "debug" / "wolf-cli")
    candidates.append(repo_root / "target" / "release" / "wolf-cli")
    candidates.append(repo_root / "target" / "debug" / "wolf-cli")

    for cand in candidates:
        if cand.is_file() and os.access(cand, os.X_OK):
            return cand

    which = shutil.which("wolf-cli")
    if which:
        return Path(which)

    raise FileNotFoundError(
        "could not locate `wolf-cli` binary; pass --wolf-cli <path>, set WOLF_CLI_BIN / CARGO_TARGET_DIR, or pass --build"
    )


def sanitize_slug(name: str) -> str:
    slug = re.sub(r"[^A-Za-z0-9._-]+", "_", name).strip("_")
    return slug[:96] or "game"


def resolve_effective_ticks(
    cli_ticks: int | None,
    enter_gameplay: bool,
    manifest_ticks: int | None = None,
) -> int:
    """Resolves `--ticks` with strict precedence: explicit CLI > manifest override > default."""
    if cli_ticks is not None:
        return cli_ticks
    if manifest_ticks is not None:
        return manifest_ticks
    return DEFAULT_ENTER_GAMEPLAY_TICKS if enter_gameplay else DEFAULT_TICKS


def resolve_game_overrides(
    args: argparse.Namespace,
    game_meta: ManifestGame | None,
) -> dict[str, Any]:
    """Resolves per-game execution parameters using strict precedence: CLI > manifest > default."""
    cli_ticks = getattr(args, "ticks", None)
    cli_input_script = getattr(args, "input_script", None)
    cli_encoding = getattr(args, "encoding", None)
    cli_dxa_keys = list(getattr(args, "dxa_key", None) or [])

    manifest_ticks = game_meta.ticks if game_meta is not None else None
    manifest_script = game_meta.input_script if game_meta is not None else None
    manifest_encoding = game_meta.encoding_override if game_meta is not None else None
    manifest_dxa_keys = list(game_meta.dxa_keys) if game_meta is not None else []

    merged_dxa_keys: list[str] = []
    for k in (*cli_dxa_keys, *manifest_dxa_keys):
        if k and k not in merged_dxa_keys:
            merged_dxa_keys.append(k)

    effective_encoding: str | None
    if cli_encoding:
        effective_encoding = normalize_encoding_name(cli_encoding)
    elif manifest_encoding:
        effective_encoding = normalize_encoding_name(manifest_encoding)
    else:
        effective_encoding = None

    return {
        "ticks": resolve_effective_ticks(
            cli_ticks, bool(getattr(args, "enter_gameplay", False)), manifest_ticks
        ),
        "input_script": cli_input_script if cli_input_script is not None else manifest_script,
        "encoding": effective_encoding,
        "dxa_keys": merged_dxa_keys,
        "expected_map_id": game_meta.expected_map_id if game_meta is not None else None,
        "waivers": game_meta.waivers if game_meta is not None else GameWaivers(),
    }


def _empty_boot_invariants() -> dict[str, int]:
    return {k: 0 for k in BOOT_INVARIANT_KEYS}


def _empty_stress_invariants() -> dict[str, int]:
    return {k: 0 for k in STRESS_HARD_INVARIANT_KEYS}


def populate_from_stress_json(
    entry: dict[str, Any],
    stress_json: dict[str, Any],
    waivers: GameWaivers | None = None,
) -> None:
    waived_invs = set(waivers.allowed_invariants) if waivers else set()
    stress_block = stress_json.get("stress") if isinstance(stress_json.get("stress"), dict) else {}
    hard_counts = {
        k: len(stress_block.get(k) or []) for k in STRESS_HARD_INVARIANT_KEYS
    }
    hard_total = sum(hard_counts.values())
    unwaived_hard = sum(
        cnt
        for k, cnt in hard_counts.items()
        if k not in waived_invs and f"stress:{k}" not in waived_invs
    )
    flickers = len(stress_block.get("picture_flickers") or [])
    boot_ok = bool(stress_json.get("boot_ok", False))
    ticks_req = int(stress_json.get("ticks_requested", entry.get("ticks_requested", 0)))
    ticks_done = int(stress_json.get("ticks_completed", 0))
    exit_req = bool(stress_json.get("exit_requested", False))
    stress_err = stress_json.get("error")

    entry["stress_hard_invariant_counts"] = hard_counts
    entry["stress_hard_violations"] = hard_total
    entry["unwaived_stress_hard_violations"] = unwaived_hard
    entry["stress_flickers"] = flickers
    entry["stress_error"] = stress_err
    entry["stress_ok"] = (
        boot_ok
        and stress_err is None
        and (ticks_done == ticks_req or exit_req)
        and hard_total == 0
    )
    entry["stress_perf_metrics"] = sanitize_perf_metrics(stress_json.get("perf_metrics"))


def parse_browser_smoke_report(
    report: dict[str, Any],
    process_ok: bool,
) -> dict[str, Any]:
    """Extracts structured browser telemetry from a `wolf-browser-smoke-report/v1` JSON dump."""
    diag = report.get("diagReport") if isinstance(report.get("diagReport"), dict) else {}
    renderer = diag.get("renderer") if isinstance(diag.get("renderer"), dict) else {}
    tex_cache = (
        renderer.get("textureCache") if isinstance(renderer.get("textureCache"), dict) else {}
    )
    atlas = renderer.get("textureAtlas") if isinstance(renderer.get("textureAtlas"), dict) else {}
    perf = diag.get("performance") if isinstance(diag.get("performance"), dict) else {}
    audio = diag.get("audio") if isinstance(diag.get("audio"), dict) else {}
    video = diag.get("video") if isinstance(diag.get("video"), dict) else {}
    compat = diag.get("compat") if isinstance(diag.get("compat"), dict) else {}
    load_prog = (
        report.get("loadProgress") if isinstance(report.get("loadProgress"), dict) else {}
    )

    video_res = int(video.get("residentBytes", 0) or 0)
    video_peak = int(video.get("peakResidentBytes", video_res) or 0)
    raw_metrics = {
        "ok": bool(process_ok),
        "cold_start_to_first_frame_ms": report.get("coldStartToFirstFrameMs"),
        "backend": renderer.get("backend"),
        "device_recovery_count": renderer.get("deviceRecoveryCount", 0),
        "fps": perf.get("fps", 0.0),
        "avg_frame_ms": perf.get("avgFrameMs", 0.0),
        "p95_frame_ms": perf.get("p95FrameMs", 0.0),
        "texture_cache_used_bytes": tex_cache.get("usedBytes", 0),
        "texture_cache_eviction_count": tex_cache.get("evictionCount", 0),
        "atlas_active_pages": atlas.get("activePages", 0),
        "atlas_utilization": atlas.get("utilization", 0.0),
        "audio_underrun_count": audio.get("underrunCount", 0),
        "video_active_streams": video.get("activeStreams", 0),
        "video_resident_bytes": video_res,
        "video_peak_resident_bytes": max(video_peak, video_res),
        "compat_cosmetic": compat.get("cosmetic", 0),
        "compat_asset_missing": compat.get("assetMissing", 0),
        "compat_logic_hazard": compat.get("logicHazard", 0),
        "load_total_bytes": load_prog.get("totalBytes", 0),
        "load_cache_hits": load_prog.get("cacheHits", 0),
        "load_cache_misses": load_prog.get("cacheMisses", 0),
    }
    return sanitize_browser_metrics(raw_metrics) or {"ok": False}


def run_browser_canary(
    entry: dict[str, Any],
    game_path: Path,
    candidate_dir: Path,
    args: argparse.Namespace,
    reports_dir: Path,
    *,
    input_script: str | None = None,
    encoding: str | None = None,
    browser_smoke_script: Path | None = None,
    node_bin: str = "node",
) -> None:
    """Runs Phase-2 `scripts/browser_smoke.mjs` for one `browser_canary: true` game."""
    started = time.monotonic()
    repo_root = Path(__file__).resolve().parent.parent
    smoke_script = browser_smoke_script or (repo_root / "scripts" / "browser_smoke.mjs")
    reports_dir.mkdir(parents=True, exist_ok=True)
    slug = sanitize_slug(str(entry.get("game_id") or entry.get("label") or "game"))
    dump_path = reports_dir / f"{slug}.json"
    dump_path.unlink(missing_ok=True)

    cmd = [
        node_bin,
        str(smoke_script),
        "--candidate",
        str(candidate_dir),
        "--game-path",
        str(game_path),
        "--allow-compat-warnings",
        "--dump-diag-report",
        str(dump_path),
    ]
    if input_script:
        cmd.extend(["--input-script", input_script])
    if encoding:
        cmd.extend(["--encoding", encoding])

    timeout_secs = int(getattr(args, "timeout_secs", 120))
    process_ok = False
    browser_error: str | None = None
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
        )
        process_ok = proc.returncode == 0
        if not process_ok:
            browser_error = (
                proc.stderr.strip()
                or proc.stdout.strip()
                or f"browser_smoke.mjs exited with code {proc.returncode}"
            )
    except subprocess.TimeoutExpired:
        entry["timed_out"] = True
        browser_error = f"browser_smoke.mjs timed out after {timeout_secs}s"
    except OSError as exc:
        browser_error = f"failed to execute browser_smoke.mjs: {exc}"

    if dump_path.is_file():
        try:
            raw_report = json.loads(dump_path.read_text(encoding="utf-8"))
            entry["browser_metrics"] = parse_browser_smoke_report(raw_report, process_ok)
        except (OSError, json.JSONDecodeError) as exc:
            entry["browser_metrics"] = sanitize_browser_metrics({"ok": False})
            browser_error = browser_error or f"failed to parse browser diag report: {exc}"
    else:
        entry["browser_metrics"] = sanitize_browser_metrics({"ok": False})

    entry["browser_error"] = browser_error
    entry["browser_elapsed_secs"] = round(time.monotonic() - started, 3)


def run_single_game(
    wolf_cli: Path,
    game_path: Path,
    idx: int,
    args: argparse.Namespace,
    frames_dir: Path | None,
    *,
    game_meta: ManifestGame | None = None,
) -> dict[str, Any]:
    started = time.monotonic()
    label = game_path.name
    overrides = resolve_game_overrides(args, game_meta)
    effective_ticks: int = overrides["ticks"]
    effective_script: str | None = overrides["input_script"]
    effective_encoding: str | None = overrides["encoding"]
    effective_dxa_keys: list[str] = overrides["dxa_keys"]
    expected_map_id: int | None = overrides["expected_map_id"]
    waivers: GameWaivers = overrides["waivers"]

    game_id = (
        game_meta.game_id
        if game_meta is not None
        else sanitize_slug(game_path.stem)
    )
    frame_path = (
        frames_dir / f"{idx:03d}_{sanitize_slug(game_id)}.png"
        if frames_dir is not None
        else None
    )
    if frame_path is not None:
        frame_path.unlink(missing_ok=True)

    entry: dict[str, Any] = {
        "game_id": game_id,
        "label": label,
        "path": str(game_path),
        "generation_bucket": game_meta.generation_bucket if game_meta else "Unknown",
        "has_heavy_media": game_meta.has_heavy_media if game_meta else False,
        "inferred_encoding": game_meta.inferred_encoding if game_meta else "auto",
        "media_summary": dict(game_meta.media_summary) if game_meta else default_media_summary(),
        "canary": game_meta.canary if game_meta else False,
        "browser_canary": game_meta.browser_canary if game_meta else False,
        "waived_logic_hazards": list(waivers.allowed_logic_hazards),
        "waived_invariants": list(waivers.allowed_invariants),
        "elapsed_secs": 0.0,
        "audit_elapsed_secs": 0.0,
        "boot_elapsed_secs": 0.0,
        "stress_elapsed_secs": 0.0,
        "browser_elapsed_secs": 0.0,
        "timed_out": False,
        "runner_error": None,
        "boot_ok": False,
        "completed_cleanly": False,
        "invariants_passed": None,
        "boot_invariant_counts": _empty_boot_invariants(),
        "boot_invariant_violations": 0,
        "unwaived_boot_invariant_violations": 0,
        "vfs_hint": "",
        "active_map_id": None,
        "expected_map_id": expected_map_id,
        "expected_map_matched": None,
        "ticks_completed": 0,
        "ticks_requested": effective_ticks,
        "boot_error": None,
        "step_error": None,
        "diagnostic_counts": {},
        "logic_hazards": {},
        "unwaived_logic_hazard_hits": 0,
        "missing_assets": {},
        "unsupported_signals": {},
        "other_warnings": {},
        "stuck_reports_count": 0,
        "stuck_logic_hazard_events": 0,
        "frame_stats": None,
        "frame_warnings": [],
        "perf_metrics": None,
        "audit_ok": None,
        "audit_failures": [],
        "stress_ok": None,
        "stress_hard_invariant_counts": _empty_stress_invariants(),
        "stress_hard_violations": 0,
        "unwaived_stress_hard_violations": 0,
        "stress_flickers": 0,
        "stress_error": None,
        "stress_perf_metrics": None,
        "browser_metrics": None,
        "browser_error": None,
    }

    # Stage 1: Optional static `audit-game`
    if getattr(args, "run_audit", False):
        audit_started = time.monotonic()
        audit_cmd = [str(wolf_cli), "audit-game", str(game_path), "--json"]
        if getattr(args, "check_invariants", False):
            audit_cmd.append("--check-invariants")
        if effective_encoding:
            audit_cmd.extend(["--encoding", effective_encoding])
        for key in effective_dxa_keys:
            audit_cmd.extend(["--dxa-key", key])
        try:
            aproc = subprocess.run(
                audit_cmd,
                capture_output=True,
                text=True,
                timeout=args.timeout_secs,
                check=False,
            )
            if aproc.stdout.strip():
                aj = json.loads(aproc.stdout)
                entry["audit_failures"] = list(aj.get("failures") or [])
                entry["audit_ok"] = len(entry["audit_failures"]) == 0 and aproc.returncode == 0
            else:
                entry["audit_failures"] = [
                    aproc.stderr.strip()
                    or f"audit-game exited with code {aproc.returncode} and empty stdout"
                ]
                entry["audit_ok"] = False
        except subprocess.TimeoutExpired:
            entry["timed_out"] = True
            entry["audit_failures"] = [f"audit-game timed out after {args.timeout_secs}s"]
            entry["audit_ok"] = False
        except (OSError, json.JSONDecodeError) as exc:
            entry["audit_failures"] = [f"audit-game error: {exc}"]
            entry["audit_ok"] = False
        entry["audit_elapsed_secs"] = round(time.monotonic() - audit_started, 3)

    # Stage 2: Headless `boot-game`
    boot_started = time.monotonic()
    cmd = [
        str(wolf_cli),
        "boot-game",
        str(game_path),
        "--ticks",
        str(effective_ticks),
        "--mode",
        args.mode,
        "--stuck-ticks",
        str(args.stuck_ticks),
        "--json",
    ]
    if args.enter_gameplay:
        cmd.append("--enter-gameplay")
    if effective_script:
        cmd.extend(["--input-script", str(effective_script)])
    if args.check_invariants:
        cmd.append("--check-invariants")
    if frame_path is not None:
        cmd.extend(["--dump-frame", str(frame_path)])
    if getattr(args, "font", None):
        cmd.extend(["--font", str(args.font)])
    if effective_encoding:
        cmd.extend(["--encoding", effective_encoding])
    for key in effective_dxa_keys:
        cmd.extend(["--dxa-key", key])

    boot_json: dict[str, Any] | None = None
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=args.timeout_secs,
            check=False,
        )
        if not proc.stdout.strip():
            entry["runner_error"] = (
                proc.stderr.strip() or f"wolf-cli exited with code {proc.returncode} and empty stdout"
            )
        else:
            boot_json = json.loads(proc.stdout)
    except subprocess.TimeoutExpired:
        entry["timed_out"] = True
        entry["runner_error"] = f"boot-game timed out after {args.timeout_secs}s"
    except OSError as exc:
        entry["runner_error"] = f"failed to execute wolf-cli: {exc}"
    except json.JSONDecodeError as exc:
        entry["runner_error"] = f"invalid JSON from wolf-cli: {exc}"
    entry["boot_elapsed_secs"] = round(time.monotonic() - boot_started, 3)

    if boot_json is not None:
        populate_from_boot_json(
            entry,
            boot_json,
            frame_path,
            args,
            effective_ticks=effective_ticks,
            expected_map_id=expected_map_id,
            waivers=waivers,
        )

    # Stage 3: Optional headless `stress-game` (`check=False` so stdout JSON is always parsed)
    if getattr(args, "run_stress", False):
        stress_started = time.monotonic()
        stress_cmd = [
            str(wolf_cli),
            "stress-game",
            str(game_path),
            "--ticks",
            str(effective_ticks),
            "--mode",
            args.mode,
            "--json",
        ]
        if args.enter_gameplay:
            stress_cmd.append("--enter-gameplay")
        if effective_script:
            stress_cmd.extend(["--input-script", str(effective_script)])
        if args.check_invariants:
            stress_cmd.append("--check-invariants")
        if getattr(args, "font", None):
            stress_cmd.extend(["--font", str(args.font)])
        if effective_encoding:
            stress_cmd.extend(["--encoding", effective_encoding])
        for key in effective_dxa_keys:
            stress_cmd.extend(["--dxa-key", key])
        try:
            sproc = subprocess.run(
                stress_cmd,
                capture_output=True,
                text=True,
                timeout=args.timeout_secs,
                check=False,
            )
            if sproc.stdout.strip():
                sj = json.loads(sproc.stdout)
                populate_from_stress_json(entry, sj, waivers=waivers)
            else:
                entry["stress_ok"] = False
                entry["stress_error"] = (
                    sproc.stderr.strip()
                    or f"stress-game exited with code {sproc.returncode} and empty stdout"
                )
        except subprocess.TimeoutExpired:
            entry["timed_out"] = True
            entry["stress_ok"] = False
            entry["stress_error"] = f"stress-game timed out after {args.timeout_secs}s"
        except (OSError, json.JSONDecodeError) as exc:
            entry["stress_ok"] = False
            entry["stress_error"] = f"stress-game error: {exc}"
        entry["stress_elapsed_secs"] = round(time.monotonic() - stress_started, 3)

    entry["elapsed_secs"] = round(time.monotonic() - started, 3)
    return entry


def populate_from_boot_json(
    entry: dict[str, Any],
    boot: dict[str, Any],
    frame_path: Path | None,
    args: argparse.Namespace,
    *,
    effective_ticks: int | None = None,
    expected_map_id: int | None = None,
    waivers: GameWaivers | None = None,
) -> None:
    entry["label"] = boot.get("label") or entry["label"]
    entry["vfs_hint"] = boot.get("vfs_hint") or ""
    entry["boot_ok"] = bool(boot.get("boot_ok", False))
    entry["boot_error"] = boot.get("boot_error")
    entry["step_error"] = boot.get("step_error")
    entry["active_map_id"] = boot.get("active_map_id")
    eff_ticks = (
        effective_ticks
        if effective_ticks is not None
        else resolve_effective_ticks(
            getattr(args, "ticks", None), bool(getattr(args, "enter_gameplay", False))
        )
    )
    entry["ticks_completed"] = int(boot.get("ticks_completed", 0))
    entry["ticks_requested"] = int(boot.get("ticks_requested", eff_ticks))
    exit_requested = bool(boot.get("exit_requested", False))
    entry["completed_cleanly"] = (
        entry["boot_ok"]
        and entry["step_error"] is None
        and (entry["ticks_completed"] == entry["ticks_requested"] or exit_requested)
    )

    exp_map = expected_map_id if expected_map_id is not None else entry.get("expected_map_id")
    entry["expected_map_id"] = exp_map
    if exp_map is not None:
        entry["expected_map_matched"] = entry["active_map_id"] == exp_map
    else:
        entry["expected_map_matched"] = None

    waived_lh = set(waivers.allowed_logic_hazards) if waivers else set(entry.get("waived_logic_hazards") or [])
    waived_invs = set(waivers.allowed_invariants) if waivers else set(entry.get("waived_invariants") or [])
    entry["waived_logic_hazards"] = sorted(waived_lh)
    entry["waived_invariants"] = sorted(waived_invs)

    invariants = boot.get("invariants") or {}
    boot_inv_counts = {k: len(invariants.get(k) or []) for k in BOOT_INVARIANT_KEYS}
    inv_violation_count = sum(boot_inv_counts.values())
    unwaived_inv_count = sum(
        cnt
        for k, cnt in boot_inv_counts.items()
        if k not in waived_invs and f"boot:{k}" not in waived_invs
    )
    entry["boot_invariant_counts"] = boot_inv_counts
    entry["boot_invariant_violations"] = inv_violation_count
    entry["unwaived_boot_invariant_violations"] = unwaived_inv_count
    if getattr(args, "check_invariants", False):
        entry["invariants_passed"] = inv_violation_count == 0

    entry["perf_metrics"] = sanitize_perf_metrics(boot.get("perf_metrics"))

    diag_counts: dict[str, int] = boot.get("diagnostic_counts") or {}
    entry["diagnostic_counts"] = diag_counts

    logic_hazards: dict[str, dict[str, Any]] = {}
    missing_assets: dict[str, dict[str, Any]] = {}
    unsupported: dict[str, dict[str, Any]] = {}
    other_warnings: dict[str, dict[str, Any]] = {}

    def record_signal(
        bucket: dict[str, dict[str, Any]], code: str, hits: int, sample: str
    ) -> None:
        if code not in bucket:
            bucket[code] = {"hits": 0, "sample": sample}
        bucket[code]["hits"] += int(hits)

    for raw_key, count in diag_counts.items():
        code, msg = parse_diag_key(raw_key)
        matched = False
        if is_logic_hazard_code(code):
            record_signal(logic_hazards, code, count, msg)
            matched = True
        if is_missing_asset_code(code):
            record_signal(missing_assets, code, count, msg)
            matched = True
        if is_unsupported_code(code):
            record_signal(unsupported, code, count, msg)
            matched = True
        if not matched:
            record_signal(other_warnings, code, count, msg)

    if entry["boot_error"] and "unsupported" in str(entry["boot_error"]).lower():
        err_text = str(entry["boot_error"])
        code = (
            "UNSUPPORTED_LEGACY_FORMAT"
            if "legacy" in err_text.lower()
            else "UNSUPPORTED_BOOT_FORMAT"
        )
        record_signal(unsupported, code, 1, err_text)

    stuck_reports = boot.get("stuck_reports") or []
    genuine_stuck = [r for r in stuck_reports if r.get("severity", "stuck") == "stuck"]
    entry["stuck_reports_count"] = len(genuine_stuck)

    stuck_hazard_events = 0
    saw_black_stuck = False
    for rep in genuine_stuck:
        if (rep.get("render") or {}).get("black_screen"):
            saw_black_stuck = True
        for ev in rep.get("recent_events") or []:
            if ev.get("kind") == "compat_logic_hazard":
                rep_count = max(1, int(ev.get("repeat_count", 1)))
                stuck_hazard_events += rep_count
                detail = str(ev.get("detail") or "")
                m = HAZARD_DETAIL_CODE_RE.search(detail)
                code = m.group(1) if m else "COMPAT_LOGIC_HAZARD"
                # Avoid double-counting when the same code was already summed from `diagnostic_counts`.
                if code not in logic_hazards:
                    record_signal(logic_hazards, code, rep_count, detail)
                elif logic_hazards[code]["hits"] < rep_count:
                    logic_hazards[code]["hits"] = rep_count

    entry["stuck_logic_hazard_events"] = stuck_hazard_events
    entry["logic_hazards"] = logic_hazards
    entry["unwaived_logic_hazard_hits"] = sum(
        int(info["hits"]) for code, info in logic_hazards.items() if code not in waived_lh
    )
    entry["missing_assets"] = missing_assets
    entry["unsupported_signals"] = unsupported
    entry["other_warnings"] = other_warnings

    dumped_frame = boot.get("dumped_frame")
    resolved_frame_path: Path | None = None
    if dumped_frame:
        if frame_path is not None and frame_path.is_file():
            resolved_frame_path = frame_path
        else:
            cand = Path(str(dumped_frame))
            if cand.is_file():
                resolved_frame_path = cand

    warnings: list[dict[str, Any]] = []
    if resolved_frame_path is not None:
        try:
            stats = analyze_png_frame(resolved_frame_path)
            entry["frame_stats"] = {
                "path": str(resolved_frame_path),
                "width": stats.width,
                "height": stats.height,
                "black_ratio": round(stats.black_ratio, 4),
                "white_ratio": round(stats.white_ratio, 4),
                "non_black_ratio": round(stats.non_black_ratio, 4),
                "sampled_unique_colors": stats.sampled_unique_colors,
            }
            if stats.black_ratio >= args.black_threshold:
                warnings.append(
                    {
                        "warning_kind": "black_frame",
                        "detail": f"dumped frame is {stats.black_ratio * 100:.1f}% black ({stats.width}x{stats.height})",
                        "black_ratio": round(stats.black_ratio, 4),
                        "white_ratio": round(stats.white_ratio, 4),
                        "frame_path": str(resolved_frame_path),
                    }
                )
            if stats.white_ratio >= args.white_threshold:
                warnings.append(
                    {
                        "warning_kind": "white_frame",
                        "detail": f"dumped frame is {stats.white_ratio * 100:.1f}% white ({stats.width}x{stats.height})",
                        "black_ratio": round(stats.black_ratio, 4),
                        "white_ratio": round(stats.white_ratio, 4),
                        "frame_path": str(resolved_frame_path),
                    }
                )
        except Exception as exc:  # noqa: BLE001
            warnings.append(
                {
                    "warning_kind": "frame_decode_error",
                    "detail": f"failed to decode PNG frame {resolved_frame_path}: {exc}",
                    "frame_path": str(resolved_frame_path),
                }
            )
    elif boot.get("frame_non_black_pixels") == 0 and entry["boot_ok"]:
        warnings.append(
            {
                "warning_kind": "black_frame",
                "detail": "wolf-cli reported frame_non_black_pixels == 0",
                "black_ratio": 1.0,
                "white_ratio": 0.0,
                "frame_path": boot.get("dumped_frame"),
            }
        )

    black_gp = invariants.get("black_gameplay_frames") or []
    if black_gp and not any(w["warning_kind"] == "black_frame" for w in warnings):
        warnings.append(
            {
                "warning_kind": "black_frame",
                "detail": f"black_gameplay_frames invariant triggered ({len(black_gp)}x): {black_gp[0].get('detail', '')}",
                "frame_path": boot.get("dumped_frame"),
            }
        )
    if saw_black_stuck and not any(w["warning_kind"] == "black_frame" for w in warnings):
        warnings.append(
            {
                "warning_kind": "black_frame",
                "detail": "StuckReport observed black_screen == true",
                "frame_path": boot.get("dumped_frame"),
            }
        )

    for rw in boot.get("frame_render_warnings") or []:
        warnings.append(
            {
                "warning_kind": "render_warning",
                "detail": str(rw),
                "frame_path": boot.get("dumped_frame"),
            }
        )

    entry["frame_warnings"] = warnings


def aggregate_signal_table(
    games: list[dict[str, Any]], field: str
) -> list[dict[str, Any]]:
    by_code: dict[str, dict[str, Any]] = {}
    for g in games:
        label = g["label"]
        for code, info in (g.get(field) or {}).items():
            rec = by_code.setdefault(
                code,
                {
                    "code": code,
                    "total_hits": 0,
                    "games_affected": 0,
                    "games": [],
                    "sample_message": info.get("sample", ""),
                },
            )
            rec["total_hits"] += int(info.get("hits", 0))
            rec["games"].append(label)
            if not rec["sample_message"] and info.get("sample"):
                rec["sample_message"] = info["sample"]

    ranked = []
    for rec in by_code.values():
        rec["games"] = sorted(set(rec["games"]))
        rec["games_affected"] = len(rec["games"])
        ranked.append(rec)
    ranked.sort(key=lambda r: (-r["games_affected"], -r["total_hits"], r["code"]))
    return ranked


def build_summary(
    games: list[dict[str, Any]],
    args: argparse.Namespace,
    corpus_dirs: list[Path],
    elapsed_total: float,
    *,
    baseline_diff: dict[str, Any] | None = None,
) -> dict[str, Any]:
    total = len(games)
    boot_ok = sum(1 for g in games if g["boot_ok"])
    clean_ok = sum(1 for g in games if g["completed_cleanly"])
    inv_checked = bool(getattr(args, "check_invariants", False))
    inv_ok = sum(1 for g in games if g.get("invariants_passed") is True)
    timeouts = sum(1 for g in games if g.get("timed_out"))
    runner_errors = sum(1 for g in games if g.get("runner_error"))
    stuck_games = sum(1 for g in games if int(g.get("stuck_reports_count", 0)) > 0)
    stuck_total = sum(int(g.get("stuck_reports_count", 0)) for g in games)

    boot_inv_total = sum(int(g.get("boot_invariant_violations", 0)) for g in games)
    unwaived_boot_inv_total = sum(
        int(g.get("unwaived_boot_invariant_violations", g.get("boot_invariant_violations", 0)))
        for g in games
    )
    audit_ran = bool(getattr(args, "run_audit", False))
    audit_ok_count = sum(1 for g in games if g.get("audit_ok") is True)
    audit_failures_total = sum(len(g.get("audit_failures") or []) for g in games)

    stress_ran = bool(getattr(args, "run_stress", False))
    stress_ok_count = sum(1 for g in games if g.get("stress_ok") is True)
    stress_hard_total = sum(int(g.get("stress_hard_violations", 0)) for g in games)
    unwaived_stress_hard_total = sum(
        int(g.get("unwaived_stress_hard_violations", g.get("stress_hard_violations", 0)))
        for g in games
    )
    stress_flickers_total = sum(int(g.get("stress_flickers", 0)) for g in games)

    browser_ran_games = [g for g in games if isinstance(g.get("browser_metrics"), dict)]
    browser_ok_count = sum(1 for g in browser_ran_games if g["browser_metrics"].get("ok") is True)
    expected_map_mismatches = sum(1 for g in games if g.get("expected_map_matched") is False)

    logic_hazards = aggregate_signal_table(games, "logic_hazards")
    missing_assets = aggregate_signal_table(games, "missing_assets")
    unsupported = aggregate_signal_table(games, "unsupported_signals")
    other_warnings = aggregate_signal_table(games, "other_warnings")

    unwaived_lh_hits = sum(
        int(
            g.get(
                "unwaived_logic_hazard_hits",
                sum(int(v["hits"]) for v in (g.get("logic_hazards") or {}).values()),
            )
        )
        for g in games
    )

    frame_warnings: list[dict[str, Any]] = []
    black_frame_games: set[str] = set()
    white_frame_games: set[str] = set()
    for g in games:
        for w in g.get("frame_warnings") or []:
            item = {"game": g["label"], **w}
            frame_warnings.append(item)
            if w.get("warning_kind") == "black_frame":
                black_frame_games.add(g["label"])
            elif w.get("warning_kind") == "white_frame":
                white_frame_games.add(g["label"])

    bw_frame_games = black_frame_games | white_frame_games
    effective_ticks = resolve_effective_ticks(
        getattr(args, "ticks", None), bool(getattr(args, "enter_gameplay", False))
    )
    denom = max(1, total)

    options_dict = {
        "ticks": effective_ticks,
        "mode": args.mode,
        "enter_gameplay": bool(args.enter_gameplay),
        "input_script": args.input_script,
        "check_invariants": inv_checked,
        "stuck_ticks": args.stuck_ticks,
        "dump_frames": not args.no_dump_frames,
        "black_threshold": args.black_threshold,
        "white_threshold": args.white_threshold,
        "run_audit": audit_ran,
        "run_stress": stress_ran,
        "run_browser_canaries": bool(getattr(args, "run_browser_canaries", False)),
        "tier": getattr(args, "tier", "full"),
        "bucket": getattr(args, "bucket", None),
        "anonymized": bool(getattr(args, "anonymize_game_ids", False)),
    }

    sanitized_for_buckets = build_sanitized_baseline(games, options_dict)
    bucket_summary = sanitized_for_buckets["bucket_summary"]

    stage_timings = {
        "audit_elapsed_secs": round(sum(float(g.get("audit_elapsed_secs", 0.0)) for g in games), 3),
        "boot_elapsed_secs": round(sum(float(g.get("boot_elapsed_secs", 0.0)) for g in games), 3),
        "stress_elapsed_secs": round(sum(float(g.get("stress_elapsed_secs", 0.0)) for g in games), 3),
        "browser_elapsed_secs": round(sum(float(g.get("browser_elapsed_secs", 0.0)) for g in games), 3),
    }

    summary: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "corpus_dirs": [str(p) for p in corpus_dirs],
        "options": options_dict,
        "elapsed_secs": round(elapsed_total, 3),
        "stage_timings_secs": stage_timings,
        "totals": {
            "games_total": total,
            "boot_ok_count": boot_ok,
            "completed_cleanly_count": clean_ok,
            "invariants_checked": inv_checked,
            "invariants_ok_count": inv_ok if inv_checked else None,
            "boot_invariant_violations_total": boot_inv_total,
            "unwaived_boot_invariant_violations_total": unwaived_boot_inv_total,
            "boot_pass_rate_pct": round(boot_ok * 100.0 / denom, 2) if total else 0.0,
            "clean_pass_rate_pct": round(clean_ok * 100.0 / denom, 2) if total else 0.0,
            "timeout_count": timeouts,
            "runner_error_count": runner_errors,
            "expected_map_mismatch_count": expected_map_mismatches,
            "audit_ran": audit_ran,
            "audit_ok_count": audit_ok_count if audit_ran else None,
            "audit_failures_total": audit_failures_total,
            "stress_ran": stress_ran,
            "stress_ok_count": stress_ok_count if stress_ran else None,
            "stress_hard_violations_total": stress_hard_total,
            "unwaived_stress_hard_violations_total": unwaived_stress_hard_total,
            "stress_flickers_total": stress_flickers_total,
            "browser_canaries_ran": len(browser_ran_games),
            "browser_canaries_ok_count": browser_ok_count,
            "stuck_games_count": stuck_games,
            "stuck_reports_total": stuck_total,
            "logic_hazard_unique_codes": len(logic_hazards),
            "logic_hazard_total_hits": sum(r["total_hits"] for r in logic_hazards),
            "unwaived_logic_hazard_total_hits": unwaived_lh_hits,
            "missing_asset_unique_codes": len(missing_assets),
            "missing_asset_total_hits": sum(r["total_hits"] for r in missing_assets),
            "missing_asset_games_count": sum(1 for g in games if g.get("missing_assets")),
            "unsupported_unique_codes": len(unsupported),
            "unsupported_total_hits": sum(r["total_hits"] for r in unsupported),
            "other_warning_unique_codes": len(other_warnings),
            "other_warning_total_hits": sum(r["total_hits"] for r in other_warnings),
            "black_frame_games_count": len(black_frame_games),
            "white_frame_games_count": len(white_frame_games),
            "black_or_white_frame_games_count": len(bw_frame_games),
            "frame_warnings_total": len(frame_warnings),
        },
        "bucket_summary": bucket_summary,
        "logic_hazards": logic_hazards,
        "missing_assets": missing_assets,
        "unsupported_signals": unsupported,
        "other_warnings": other_warnings,
        "frame_warnings": frame_warnings,
        "baseline_diff": baseline_diff,
        "games": games,
    }
    return summary


def _md_escape(text: str, max_len: int = 120) -> str:
    clean = str(text).replace("\r", " ").replace("\n", " ").replace("|", "\\|").strip()
    if len(clean) > max_len:
        return clean[: max_len - 3] + "..."
    return clean


def render_markdown_summary(summary: dict[str, Any]) -> str:
    t = summary["totals"]
    lines: list[str] = [
        "# WOLF Corpus Batch Regression Summary",
        "",
        f"- **Generated (UTC)**: `{summary['generated_at_utc']}`",
        f"- **Corpus Dirs**: {', '.join(f'`{d}`' for d in summary['corpus_dirs']) or '*(manifest)*'}",
        f"- **Mode / Ticks**: `{summary['options']['mode']}` / `{summary['options']['ticks']}` ticks "
        f"(elapsed `{summary['elapsed_secs']}s`)",
        "",
        "## Overview",
        "",
        "| Metric | Value |",
        "| --- | ---: |",
        f"| Games scanned | {t['games_total']} |",
        f"| Boot pass rate | {t['boot_ok_count']}/{t['games_total']} ({t['boot_pass_rate_pct']:.2f}%) |",
        f"| Clean tick completion | {t['completed_cleanly_count']}/{t['games_total']} ({t['clean_pass_rate_pct']:.2f}%) |",
        f"| Timeouts / runner errors | {t['timeout_count']} / {t['runner_error_count']} |",
        f"| StuckDetector (`stuck`) games / reports | {t['stuck_games_count']} / {t['stuck_reports_total']} |",
        f"| `LogicHazard` unique codes / total hits | {t['logic_hazard_unique_codes']} / {t['logic_hazard_total_hits']} |",
        f"| Missing-asset warnings (codes / hits / games) | {t['missing_asset_unique_codes']} / {t['missing_asset_total_hits']} / {t['missing_asset_games_count']} |",
        f"| `UNSUPPORTED_*` unique codes / total hits | {t['unsupported_unique_codes']} / {t['unsupported_total_hits']} |",
        f"| Other runtime diagnostics (codes / hits) | {t['other_warning_unique_codes']} / {t['other_warning_total_hits']} |",
        f"| Black-frame / White-frame warning games | {t['black_frame_games_count']} / {t['white_frame_games_count']} |",
        "",
    ]

    extra_rows: list[str] = []
    if t.get("invariants_checked"):
        extra_rows.append(
            f"| Boot invariants passed / violations | {t['invariants_ok_count']}/{t['games_total']} ({t.get('boot_invariant_violations_total', 0)} violations) |"
        )
    if t.get("audit_ran"):
        extra_rows.append(
            f"| Static audit OK / failures | {t['audit_ok_count']}/{t['games_total']} ({t.get('audit_failures_total', 0)} failures) |"
        )
    if t.get("stress_ran"):
        extra_rows.append(
            f"| Stress OK / hard violations / flickers | {t['stress_ok_count']}/{t['games_total']} ({t.get('stress_hard_violations_total', 0)} hard, {t.get('stress_flickers_total', 0)} flickers) |"
        )
    if t.get("browser_canaries_ran", 0) > 0:
        extra_rows.append(
            f"| Browser canaries OK | {t['browser_canaries_ok_count']}/{t['browser_canaries_ran']} |"
        )
    if extra_rows:
        for offset, row in enumerate(extra_rows):
            lines.insert(13 + offset, row)

    if summary.get("bucket_summary"):
        lines.extend(render_bucket_summary_markdown(summary["bucket_summary"]))

    if summary.get("baseline_diff"):
        lines.extend(render_baseline_diff_markdown(summary["baseline_diff"]))

    lines.extend(["## Ranked `LogicHazard` Signals", ""])
    if summary["logic_hazards"]:
        lines.extend(
            [
                "| Code | Games | Total Hits | Sample Message |",
                "| --- | ---: | ---: | --- |",
            ]
        )
        for item in summary["logic_hazards"]:
            lines.append(
                f"| `{item['code']}` | {item['games_affected']} | {item['total_hits']} | "
                f"{_md_escape(item['sample_message'])} |"
            )
    else:
        lines.append("None observed.")
    lines.append("")

    lines.extend(["## Ranked Missing-Asset Signals", ""])
    if summary.get("missing_assets"):
        lines.extend(
            [
                "| Code | Games | Total Hits | Sample Message |",
                "| --- | ---: | ---: | --- |",
            ]
        )
        for item in summary["missing_assets"]:
            lines.append(
                f"| `{item['code']}` | {item['games_affected']} | {item['total_hits']} | "
                f"{_md_escape(item['sample_message'])} |"
            )
    else:
        lines.append("None observed.")
    lines.append("")

    lines.extend(["## Ranked `UNSUPPORTED_*` Signals", ""])
    if summary["unsupported_signals"]:
        lines.extend(
            [
                "| Code | Games | Total Hits | Sample Message |",
                "| --- | ---: | ---: | --- |",
            ]
        )
        for item in summary["unsupported_signals"]:
            lines.append(
                f"| `{item['code']}` | {item['games_affected']} | {item['total_hits']} | "
                f"{_md_escape(item['sample_message'])} |"
            )
    else:
        lines.append("None observed.")
    lines.append("")

    lines.extend(["## Ranked Other Runtime Diagnostics", ""])
    if summary.get("other_warnings"):
        lines.extend(
            [
                "| Code | Games | Total Hits | Sample Message |",
                "| --- | ---: | ---: | --- |",
            ]
        )
        for item in summary["other_warnings"]:
            lines.append(
                f"| `{item['code']}` | {item['games_affected']} | {item['total_hits']} | "
                f"{_md_escape(item['sample_message'])} |"
            )
    else:
        lines.append("None observed.")
    lines.append("")

    lines.extend(["## Black / White Frame Warnings", ""])
    if summary["frame_warnings"]:
        lines.extend(
            [
                "| Game | Kind | Detail |",
                "| --- | --- | --- |",
            ]
        )
        for fw in summary["frame_warnings"]:
            lines.append(
                f"| `{_md_escape(fw['game'], 60)}` | `{fw['warning_kind']}` | "
                f"{_md_escape(fw.get('detail', ''))} |"
            )
    else:
        lines.append("None observed.")
    lines.append("")

    lines.extend(
        [
            "## Per-Game Results",
            "",
            "| Game | Bucket | VFS | Status | Ticks | Map | P95 (µs) | Stuck | LogicHazards | MissingAssets | Unsupported | OtherDiag | Frame |",
            "| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
        ]
    )
    for g in summary["games"]:
        status = (
            "OK"
            if g["completed_cleanly"]
            else ("TIMEOUT" if g["timed_out"] else ("BOOT_FAIL" if not g["boot_ok"] else "STEP_FAIL"))
        )
        lh_hits = sum(int(v["hits"]) for v in (g.get("logic_hazards") or {}).values())
        ma_hits = sum(int(v["hits"]) for v in (g.get("missing_assets") or {}).values())
        unsup_hits = sum(int(v["hits"]) for v in (g.get("unsupported_signals") or {}).values())
        other_hits = sum(int(v["hits"]) for v in (g.get("other_warnings") or {}).values())
        warn_kinds = sorted({w["warning_kind"] for w in (g.get("frame_warnings") or [])})
        frame_col = ", ".join(warn_kinds) if warn_kinds else "ok"
        map_col = "-" if g["active_map_id"] is None else str(g["active_map_id"])
        pm = g.get("perf_metrics") or {}
        tick_pm = pm.get("vm_tick_us") if isinstance(pm, dict) else {}
        p95_col = (
            str(tick_pm["p95_us"])
            if isinstance(tick_pm, dict) and tick_pm.get("count", 0) > 0
            else "-"
        )
        bucket_col = _md_escape(g.get("generation_bucket") or "Unknown", 18)
        lines.append(
            f"| `{_md_escape(g['label'], 56)}` | `{bucket_col}` | `{_md_escape(g['vfs_hint'] or '-', 20)}` | "
            f"{status} | {g['ticks_completed']}/{g['ticks_requested']} | {map_col} | {p95_col} | "
            f"{g['stuck_reports_count']} | {lh_hits} | {ma_hits} | {unsup_hits} | {other_hits} | {frame_col} |"
        )
    lines.append("")
    return "\n".join(lines)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--corpus-dir",
        action="append",
        default=[],
        help="Directory (or single .zip) containing WOLF games; repeatable. Overrides manifest root when combined with --manifest.",
    )
    parser.add_argument(
        "--init-manifest",
        default=None,
        help="Scan --corpus-dir with `wolf-cli inspect-game --json` and write a `wolf-corpus-manifest/v1` JSON file, then exit.",
    )
    parser.add_argument(
        "--canary-per-bucket",
        type=int,
        default=None,
        help=(
            "For --init-manifest: mark up to N representative games per generation bucket as canary "
            "(default: 1, or 0 when --canary-game/--browser-canary-game is given; pass 0 to leave all canary flags false)."
        ),
    )
    parser.add_argument(
        "--browser-canary-per-bucket",
        type=int,
        default=None,
        help=(
            "For --init-manifest: mark up to N representative games per generation bucket as browser_canary "
            "(default: min(1, canary-per-bucket), or 0 when --canary-game/--browser-canary-game is given; pass 0 to disable)."
        ),
    )
    parser.add_argument(
        "--canary-game",
        action="append",
        default=[],
        help=(
            "For --init-manifest: mark games matching this game_id or relative path substring as canary "
            "(repeatable; disables automatic per-bucket canary selection unless --canary-per-bucket is also set)."
        ),
    )
    parser.add_argument(
        "--browser-canary-game",
        action="append",
        default=[],
        help=(
            "For --init-manifest: mark games matching this game_id or relative path substring as browser_canary "
            "(repeatable; disables automatic per-bucket selection unless --browser-canary-per-bucket is also set)."
        ),
    )
    parser.add_argument(
        "--manifest",
        default=None,
        help="Path to a `wolf-corpus-manifest/v1` JSON manifest selecting targets, buckets, overrides, and waivers.",
    )
    parser.add_argument(
        "--tier",
        choices=VALID_TIERS,
        default="full",
        help="Manifest tier filter: `canary` (canary or browser_canary) or `full` (default: full).",
    )
    parser.add_argument(
        "--bucket",
        choices=VALID_BUCKET_FILTERS,
        default=None,
        help="Filter manifest targets by generation bucket (`G1-Classic2x`..`G5-ProChaCha`, `Unknown`) or `HeavyMedia`.",
    )
    parser.add_argument(
        "--anonymize-game-ids",
        action="store_true",
        help="Emit anonymized `g-<sha256[:12]>` game_ids during --init-manifest or ad-hoc --corpus-dir runs.",
    )
    parser.add_argument(
        "--recursive",
        action="store_true",
        help="Recursively scan subdirectories beneath each --corpus-dir.",
    )
    parser.add_argument(
        "--dedupe-by-name",
        action="store_true",
        help="Skip duplicate game filenames across multiple --corpus-dir inputs.",
    )
    parser.add_argument(
        "--filter",
        default=None,
        help="Case-insensitive substring filter on game_id, relative path, or filename.",
    )
    parser.add_argument(
        "--limit",
        type=int,
        default=None,
        help="Process at most N discovered games (useful for quick smoke checks).",
    )
    parser.add_argument(
        "--wolf-cli",
        default=None,
        help="Path to compiled `wolf-cli` executable (auto-detected if omitted).",
    )
    parser.add_argument(
        "--build",
        action="store_true",
        help="Build `wolf-cli` (`cargo build --release -p wolf-cli`) before scanning.",
    )
    parser.add_argument(
        "--output-dir",
        default="wolf-corpus-regression-out",
        help="Output directory for summary.json, summary.md, and dumped frames.",
    )
    parser.add_argument(
        "--json-out",
        default=None,
        help="Explicit output path for JSON summary (defaults to <output-dir>/summary.json).",
    )
    parser.add_argument(
        "--md-out",
        default=None,
        help="Explicit output path for Markdown summary (defaults to <output-dir>/summary.md).",
    )
    parser.add_argument(
        "--ticks",
        type=int,
        default=None,
        help=(
            "Explicit tick override for `wolf-cli boot-game`/`stress-game` (overrides manifest `ticks`; "
            f"default: {DEFAULT_TICKS}, or {DEFAULT_ENTER_GAMEPLAY_TICKS} when --enter-gameplay is set)."
        ),
    )
    parser.add_argument(
        "--mode",
        choices=("compat", "strict"),
        default="compat",
        help="Execution mode for `wolf-cli` (default: compat).",
    )
    parser.add_argument(
        "--encoding",
        default=None,
        help="Optional explicit `--encoding` override (`auto|utf8|cp932|gbk|big5|cp1252`; overrides manifest `encoding_override`).",
    )
    parser.add_argument(
        "--enter-gameplay",
        action="store_true",
        help="Forward --enter-gameplay to `wolf-cli boot-game` and `stress-game`.",
    )
    parser.add_argument(
        "--input-script",
        default=None,
        help="Optional scripted input sequence (overrides manifest `input_script`).",
    )
    parser.add_argument(
        "--check-invariants",
        action="store_true",
        help="Forward --check-invariants to `wolf-cli` stages.",
    )
    parser.add_argument(
        "--stuck-ticks",
        type=int,
        default=600,
        help="Consecutive stagnant ticks threshold for StuckDetector (default: 600; 0 disables).",
    )
    parser.add_argument(
        "--no-dump-frames",
        action="store_true",
        help="Disable per-game PNG frame dumps and pixel black/white analysis.",
    )
    parser.add_argument(
        "--black-threshold",
        type=float,
        default=0.98,
        help="Fraction of near-black pixels (R,G,B <= 5) triggering black_frame warning (default: 0.98).",
    )
    parser.add_argument(
        "--white-threshold",
        type=float,
        default=0.98,
        help="Fraction of near-white pixels (R,G,B >= 250) triggering white_frame warning (default: 0.98).",
    )
    parser.add_argument(
        "--run-audit",
        action="store_true",
        help="Stage 1: run `wolf-cli audit-game --json` per game to collect static parse failures.",
    )
    parser.add_argument(
        "--run-stress",
        action="store_true",
        help="Stage 3: run `wolf-cli stress-game --json` per game to check 10 hard stress invariants + picture flickers.",
    )
    parser.add_argument(
        "--run-browser-canaries",
        action="store_true",
        help="Stage 4 (Phase 2): run `scripts/browser_smoke.mjs` for manifest games marked `browser_canary: true` (requires --candidate).",
    )
    parser.add_argument(
        "--candidate",
        default=None,
        help="Built `wolf-web` candidate directory required by --run-browser-canaries.",
    )
    parser.add_argument(
        "--browser-jobs",
        type=int,
        default=1,
        help="Concurrency for Phase-2 browser canary runs (default: 1 = serial GPU isolation).",
    )
    parser.add_argument(
        "--font",
        default=None,
        help="Optional fallback TTF/TTC font path forwarded to `wolf-cli --font`.",
    )
    parser.add_argument(
        "--dxa-key",
        action="append",
        default=[],
        help="Optional custom DXA v8 key string forwarded to `wolf-cli` (merged with manifest `dxa_key`); repeatable.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=max(1, min(4, os.cpu_count() or 1)),
        help="Number of concurrent Phase-1 `wolf-cli` worker processes (default: min(4, cpu_count)).",
    )
    parser.add_argument(
        "--timeout-secs",
        type=int,
        default=120,
        help="Per-stage subprocess timeout in seconds (default: 120).",
    )
    # Baseline & diff flags
    parser.add_argument(
        "--save-baseline",
        default=None,
        help="Write a privacy-allowlisted `wolf-corpus-baseline/v1` JSON snapshot to this path.",
    )
    parser.add_argument(
        "--baseline",
        default=None,
        help="Diff current run against a saved `wolf-corpus-baseline/v1` JSON baseline.",
    )
    parser.add_argument(
        "--perf-regression-pct",
        type=float,
        default=DEFAULT_PERF_REGRESSION_PCT,
        help=f"Relative %% increase threshold for vm_tick_us.p95_us alerts (default: {DEFAULT_PERF_REGRESSION_PCT}).",
    )
    parser.add_argument(
        "--perf-min-delta-us",
        type=int,
        default=DEFAULT_PERF_MIN_DELTA_US,
        help=f"Minimum absolute delta (µs) for vm_tick_us.p95_us alerts (default: {DEFAULT_PERF_MIN_DELTA_US}).",
    )
    parser.add_argument(
        "--mem-regression-pct",
        type=float,
        default=DEFAULT_MEM_REGRESSION_PCT,
        help=f"Relative %% increase threshold for memory/VFS/video peak alerts (default: {DEFAULT_MEM_REGRESSION_PCT}).",
    )
    parser.add_argument(
        "--mem-min-delta-bytes",
        type=int,
        default=DEFAULT_MEM_MIN_DELTA_BYTES,
        help=f"Minimum absolute delta (bytes) for memory/VFS/video peak alerts (default: {DEFAULT_MEM_MIN_DELTA_BYTES}).",
    )
    parser.add_argument(
        "--fail-on-perf-regression",
        action="store_true",
        help="Exit non-zero when dual-threshold `PERF_REGRESSION` alerts trigger during --baseline diff.",
    )
    # Absolute CI gates
    parser.add_argument(
        "--min-boot-rate",
        type=float,
        default=None,
        help="Optional CI gate: exit non-zero if boot_pass_rate_pct < MIN_BOOT_RATE.",
    )
    parser.add_argument(
        "--max-logic-hazards",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if unwaived logic_hazard hits > MAX_LOGIC_HAZARDS.",
    )
    parser.add_argument(
        "--max-missing-assets",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if missing_asset_total_hits > MAX_MISSING_ASSETS.",
    )
    parser.add_argument(
        "--fail-on-missing-assets",
        action="store_true",
        help="Optional CI gate shorthand for --max-missing-assets 0.",
    )
    parser.add_argument(
        "--max-frame-warnings",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if unique games with black/white frame warnings > MAX_FRAME_WARNINGS.",
    )
    parser.add_argument(
        "--max-invariant-violations",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if unwaived boot invariant violations > MAX_INVARIANT_VIOLATIONS.",
    )
    parser.add_argument(
        "--max-stress-violations",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if unwaived stress hard invariant violations > MAX_STRESS_VIOLATIONS.",
    )
    parser.add_argument(
        "--max-stress-flickers",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if total stress picture_flickers > MAX_STRESS_FLICKERS.",
    )
    parser.add_argument(
        "--max-stuck-games",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if stuck_games_count > MAX_STUCK_GAMES.",
    )
    parser.add_argument(
        "--max-audit-failures",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if total audit_failures > MAX_AUDIT_FAILURES.",
    )
    parser.add_argument(
        "--max-timeouts",
        type=int,
        default=None,
        help="Optional CI gate: exit non-zero if timeout_count > MAX_TIMEOUTS.",
    )
    return parser


def _build_adhoc_manifest_games(
    corpus_dirs: list[Path],
    args: argparse.Namespace,
) -> list[ManifestGame]:
    paths = discover_games(
        corpus_dirs,
        recursive=args.recursive,
        dedupe_by_name=args.dedupe_by_name,
        name_filter=args.filter,
    )
    if args.limit is not None:
        paths = paths[: max(0, args.limit)]

    roots_resolved = [p.resolve() for p in corpus_dirs]
    used_ids: set[str] = set()
    games: list[ManifestGame] = []
    for p in paths:
        rp = p.resolve()
        rel = p.name
        for r in roots_resolved:
            if rp == r:
                rel = p.name
                break
            try:
                rel = rp.relative_to(r).as_posix()
                break
            except ValueError:
                continue
        gid = compute_game_id(rel, used_ids, anonymize=bool(args.anonymize_game_ids))
        games.append(ManifestGame(game_id=gid, rel_path=rel, resolved_path=p))
    return games


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    corpus_dirs = [Path(d) for d in (args.corpus_dir or [])]

    # Mode 1: `--init-manifest`
    if args.init_manifest:
        if not corpus_dirs:
            print("error: --init-manifest requires --corpus-dir", file=sys.stderr)
            return 2
        if len(corpus_dirs) > 1:
            print(
                "error: --init-manifest accepts a single --corpus-dir root so manifest paths remain relative",
                file=sys.stderr,
            )
            return 2
        if args.canary_per_bucket is not None and args.canary_per_bucket < 0:
            print(
                f"error: --canary-per-bucket must be >= 0, got {args.canary_per_bucket}",
                file=sys.stderr,
            )
            return 2
        if args.browser_canary_per_bucket is not None and args.browser_canary_per_bucket < 0:
            print(
                f"error: --browser-canary-per-bucket must be >= 0, got {args.browser_canary_per_bucket}",
                file=sys.stderr,
            )
            return 2
        wolf_cli = resolve_wolf_cli(args.wolf_cli, args.build)
        out_manifest = Path(args.init_manifest)
        manifest = init_manifest(
            wolf_cli,
            corpus_dirs[0],
            out_manifest,
            recursive=args.recursive,
            dxa_keys=list(args.dxa_key or []),
            anonymize=bool(args.anonymize_game_ids),
            jobs=max(1, args.jobs),
            timeout_secs=args.timeout_secs,
            dedupe_by_name=args.dedupe_by_name,
            name_filter=args.filter,
            limit=args.limit,
            canary_per_bucket=args.canary_per_bucket,
            browser_canary_per_bucket=args.browser_canary_per_bucket,
            canary_games=list(args.canary_game or []),
            browser_canary_games=list(args.browser_canary_game or []),
        )
        canary_count = sum(
            1
            for rec in manifest["games"]
            if rec.get("canary") or rec.get("browser_canary")
        )
        browser_canary_count = sum(
            1 for rec in manifest["games"] if rec.get("browser_canary")
        )
        print(
            f"corpus-manifest: initialized {len(manifest['games'])} games "
            f"({canary_count} canary, {browser_canary_count} browser_canary) -> {out_manifest}"
        )
        return 0

    if (
        args.canary_per_bucket is not None
        or args.browser_canary_per_bucket is not None
        or args.canary_game
        or args.browser_canary_game
    ):
        print(
            "error: --canary-per-bucket, --browser-canary-per-bucket, --canary-game, and "
            "--browser-canary-game can only be used with --init-manifest",
            file=sys.stderr,
        )
        return 2

    if not args.manifest and not corpus_dirs:
        print("error: provide at least one of --manifest or --corpus-dir", file=sys.stderr)
        return 2

    if args.run_browser_canaries:
        if not args.candidate:
            print("error: --run-browser-canaries requires --candidate <dir>", file=sys.stderr)
            return 2
        if not Path(args.candidate).is_dir():
            print(f"error: --candidate directory not found: {args.candidate}", file=sys.stderr)
            return 2

    wolf_cli = resolve_wolf_cli(args.wolf_cli, args.build)

    manifest_games: list[ManifestGame]
    if args.manifest:
        corpus_override = corpus_dirs[0] if corpus_dirs else None
        try:
            _meta, manifest_games = load_and_filter_manifest(
                Path(args.manifest),
                corpus_dir_override=corpus_override,
                tier=args.tier,
                bucket=args.bucket,
                name_filter=args.filter,
                limit=args.limit,
            )
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            print(f"error: failed to load manifest {args.manifest}: {exc}", file=sys.stderr)
            return 2
        if not corpus_dirs:
            corpus_dirs = [_meta["base_root"]]
    else:
        manifest_games = _build_adhoc_manifest_games(corpus_dirs, args)

    if not manifest_games:
        if args.manifest:
            total_in_manifest = int(_meta.get("total_manifest_games", 0))
            canary_in_manifest = int(_meta.get("canary_manifest_games", 0))
            if total_in_manifest == 0:
                print(
                    f"error: manifest {args.manifest} contains 0 games",
                    file=sys.stderr,
                )
            elif args.tier == "canary" and canary_in_manifest == 0:
                print(
                    f"error: manifest {args.manifest} has {total_in_manifest} games, but 0 are "
                    f'marked canary or browser_canary for --tier canary (set "canary": true / '
                    f'"browser_canary": true in the manifest, or re-run --init-manifest with '
                    f"--canary-per-bucket / --canary-game)",
                    file=sys.stderr,
                )
            else:
                active_filters: list[str] = []
                if args.tier != "full":
                    active_filters.append(f"--tier {args.tier}")
                if args.bucket is not None:
                    active_filters.append(f"--bucket {args.bucket}")
                if args.filter:
                    active_filters.append(f"--filter {args.filter!r}")
                if args.limit is not None:
                    active_filters.append(f"--limit {args.limit}")
                filter_desc = ", ".join(active_filters) or "active filters"
                print(
                    f"error: manifest {args.manifest} has {total_in_manifest} games, "
                    f"but 0 matched {filter_desc}",
                    file=sys.stderr,
                )
        elif args.filter:
            print(
                f"error: no WOLF games (.zip or game directories) discovered matching --filter {args.filter!r}",
                file=sys.stderr,
            )
        else:
            print(
                "error: no WOLF games (.zip or game directories) discovered",
                file=sys.stderr,
            )
        return 2

    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    frames_dir = None if args.no_dump_frames else (out_dir / "frames")
    if frames_dir is not None:
        frames_dir.mkdir(parents=True, exist_ok=True)

    json_out = Path(args.json_out) if args.json_out else (out_dir / "summary.json")
    md_out = Path(args.md_out) if args.md_out else (out_dir / "summary.md")
    json_out.parent.mkdir(parents=True, exist_ok=True)
    md_out.parent.mkdir(parents=True, exist_ok=True)

    started = time.monotonic()

    # Phase 1: Native `wolf-cli` stages (audit + boot + optional stress) concurrently across `--jobs`.
    results: list[dict[str, Any]] = []
    meta_by_id = {mg.game_id: mg for mg in manifest_games}
    workers = max(1, args.jobs)
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [
            pool.submit(
                run_single_game,
                wolf_cli,
                mg.resolved_path,
                idx,
                args,
                frames_dir,
                game_meta=mg,
            )
            for idx, mg in enumerate(manifest_games)
        ]
        for fut in futures:
            results.append(fut.result())

    # Phase 2: Isolated browser canaries (`browser_canary: true`) after Phase 1 completes.
    if args.run_browser_canaries:
        cand_dir = Path(args.candidate)
        browser_reports_dir = out_dir / "browser-reports"
        canary_pairs: list[tuple[dict[str, Any], ManifestGame]] = [
            (res, meta_by_id[res["game_id"]])
            for res in results
            if res["game_id"] in meta_by_id and meta_by_id[res["game_id"]].browser_canary
        ]
        if not canary_pairs:
            print(
                "warning: --run-browser-canaries was enabled, but 0 selected games have browser_canary=true",
                file=sys.stderr,
            )
        browser_workers = max(1, int(args.browser_jobs))
        with concurrent.futures.ThreadPoolExecutor(max_workers=browser_workers) as bpool:
            bfutures = []
            for res, mg in canary_pairs:
                ovr = resolve_game_overrides(args, mg)
                bfutures.append(
                    bpool.submit(
                        run_browser_canary,
                        res,
                        mg.resolved_path,
                        cand_dir,
                        args,
                        browser_reports_dir,
                        input_script=ovr["input_script"],
                        encoding=ovr["encoding"],
                    )
                )
            for bfut in bfutures:
                bfut.result()

    results.sort(key=lambda r: (str(r.get("game_id") or "").lower(), r["label"].lower()))
    elapsed_total = time.monotonic() - started

    # Build strictly allowlisted baseline snapshot for `--save-baseline` and/or `--baseline` diff.
    summary_pre = build_summary(results, args, corpus_dirs, elapsed_total)
    current_baseline = build_sanitized_baseline(
        results,
        summary_pre["options"],
        generated_at_utc=summary_pre["generated_at_utc"],
    )

    if args.save_baseline:
        save_path = Path(args.save_baseline)
        save_path.parent.mkdir(parents=True, exist_ok=True)
        save_path.write_text(
            json.dumps(current_baseline, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )

    baseline_diff: dict[str, Any] | None = None
    if args.baseline:
        try:
            saved_baseline = load_baseline(Path(args.baseline))
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            print(f"error: failed to load baseline {args.baseline}: {exc}", file=sys.stderr)
            return 2
        waivers_by_game = {
            mg.game_id: mg.waivers.to_dict() for mg in manifest_games
        }
        baseline_diff = diff_against_baseline(
            current_baseline,
            saved_baseline,
            waivers_by_game=waivers_by_game,
            perf_regression_pct=args.perf_regression_pct,
            perf_min_delta_us=args.perf_min_delta_us,
            mem_regression_pct=args.mem_regression_pct,
            mem_min_delta_bytes=args.mem_min_delta_bytes,
        )

    summary = build_summary(
        results,
        args,
        corpus_dirs,
        elapsed_total,
        baseline_diff=baseline_diff,
    )
    md_text = render_markdown_summary(summary)

    json_out.write_text(json.dumps(summary, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")
    md_out.write_text(md_text, encoding="utf-8")

    totals = summary["totals"]
    print(
        f"corpus-regression: {totals['boot_ok_count']}/{totals['games_total']} booted "
        f"({totals['boot_pass_rate_pct']:.2f}%), "
        f"clean={totals['completed_cleanly_count']}/{totals['games_total']}, "
        f"logic_hazards={totals['logic_hazard_total_hits']} ({totals['logic_hazard_unique_codes']} codes), "
        f"missing_assets={totals['missing_asset_total_hits']} ({totals['missing_asset_unique_codes']} codes), "
        f"unsupported={totals['unsupported_total_hits']} ({totals['unsupported_unique_codes']} codes), "
        f"other_diag={totals['other_warning_total_hits']} ({totals['other_warning_unique_codes']} codes), "
        f"black_frames={totals['black_frame_games_count']}, white_frames={totals['white_frame_games_count']}"
    )
    print(f"  JSON: {json_out}")
    print(f"  MD:   {md_out}")
    if args.save_baseline:
        print(f"  BASE: {args.save_baseline}")

    failed_gate = False
    if args.min_boot_rate is not None and totals["boot_pass_rate_pct"] < args.min_boot_rate:
        print(
            f"gate failed: boot_pass_rate_pct {totals['boot_pass_rate_pct']:.2f}% < {args.min_boot_rate:.2f}%",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_logic_hazards is not None
        and totals["unwaived_logic_hazard_total_hits"] > args.max_logic_hazards
    ):
        print(
            f"gate failed: unwaived logic_hazard hits {totals['unwaived_logic_hazard_total_hits']} > {args.max_logic_hazards}",
            file=sys.stderr,
        )
        failed_gate = True
    max_missing_assets = 0 if args.fail_on_missing_assets else args.max_missing_assets
    if (
        max_missing_assets is not None
        and totals["missing_asset_total_hits"] > max_missing_assets
    ):
        print(
            f"gate failed: missing_asset_total_hits {totals['missing_asset_total_hits']} > {max_missing_assets}",
            file=sys.stderr,
        )
        failed_gate = True
    bw_games = totals["black_or_white_frame_games_count"]
    if args.max_frame_warnings is not None and bw_games > args.max_frame_warnings:
        print(
            f"gate failed: black/white frame warning games {bw_games} > {args.max_frame_warnings}",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_invariant_violations is not None
        and totals["unwaived_boot_invariant_violations_total"] > args.max_invariant_violations
    ):
        print(
            f"gate failed: unwaived boot invariant violations {totals['unwaived_boot_invariant_violations_total']} > {args.max_invariant_violations}",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_stress_violations is not None
        and totals["unwaived_stress_hard_violations_total"] > args.max_stress_violations
    ):
        print(
            f"gate failed: unwaived stress hard invariant violations {totals['unwaived_stress_hard_violations_total']} > {args.max_stress_violations}",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_stress_flickers is not None
        and totals["stress_flickers_total"] > args.max_stress_flickers
    ):
        print(
            f"gate failed: stress_flickers_total {totals['stress_flickers_total']} > {args.max_stress_flickers}",
            file=sys.stderr,
        )
        failed_gate = True
    if args.max_stuck_games is not None and totals["stuck_games_count"] > args.max_stuck_games:
        print(
            f"gate failed: stuck_games_count {totals['stuck_games_count']} > {args.max_stuck_games}",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_audit_failures is not None
        and totals["audit_failures_total"] > args.max_audit_failures
    ):
        print(
            f"gate failed: audit_failures_total {totals['audit_failures_total']} > {args.max_audit_failures}",
            file=sys.stderr,
        )
        failed_gate = True
    if args.max_timeouts is not None and totals["timeout_count"] > args.max_timeouts:
        print(
            f"gate failed: timeout_count {totals['timeout_count']} > {args.max_timeouts}",
            file=sys.stderr,
        )
        failed_gate = True
    if totals["expected_map_mismatch_count"] > 0:
        print(
            f"gate failed: expected_map_mismatch_count == {totals['expected_map_mismatch_count']}",
            file=sys.stderr,
        )
        failed_gate = True

    if baseline_diff is not None:
        if baseline_diff["has_compat_regressions"]:
            print(
                f"baseline compat gate failed: {len(baseline_diff['compat_regressions'])} hard regression(s)",
                file=sys.stderr,
            )
            for reg in baseline_diff["compat_regressions"]:
                print(f"  COMPAT_REGRESSION [{reg['game_id']}] {reg['detail']}", file=sys.stderr)
            failed_gate = True
        if baseline_diff["has_perf_regressions"]:
            for alert in baseline_diff["perf_regressions"]:
                print(f"  PERF_REGRESSION [{alert['game_id']}] {alert['detail']}", file=sys.stderr)
            if args.fail_on_perf_regression:
                print(
                    f"baseline perf gate failed: {len(baseline_diff['perf_regressions'])} PERF_REGRESSION alert(s)",
                    file=sys.stderr,
                )
                failed_gate = True

    return 1 if failed_gate else 0


if __name__ == "__main__":
    raise SystemExit(main())
