#!/usr/bin/env python3
"""Reusable headless corpus batch regression runner for `wolf-web` (`wolf-cli`).

Scans one or more configurable `--corpus-dir` directories (zero hardcoded host paths),
executes `wolf-cli boot-game --json` (plus optional `audit-game --json` and PNG frame
pixel inspection) in parallel, and emits structured JSON + Markdown summaries covering:
  - Boot & clean-completion pass rates
  - Ranked `LogicHazard` diagnostic and `StuckDetector` counts
  - Ranked `UNSUPPORTED_*` signal counts
  - Black-frame and white-frame visual warnings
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

SCHEMA_VERSION = 1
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


def is_game_directory(path: Path) -> bool:
    if not path.is_dir():
        return False
    for marker in GAME_DIR_MARKERS:
        if (path / marker).exists():
            return True
    return False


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

    def maybe_add(candidate: Path) -> None:
        real = candidate.resolve()
        if real in seen_real:
            return
        if name_filter and name_filter.lower() not in candidate.name.lower():
            return
        if dedupe_by_name:
            norm_name = candidate.name.lower()
            if norm_name in seen_names:
                return
            seen_names.add(norm_name)
        seen_real.add(real)
        found.append(candidate)

    for root in corpus_dirs:
        if not root.exists():
            raise FileNotFoundError(f"corpus directory not found: {root}")
        if root.is_file():
            if root.suffix.lower() == ".zip":
                maybe_add(root)
            continue
        if not root.is_dir():
            continue
        if is_game_directory(root):
            maybe_add(root)
            continue

        if recursive:
            for dirpath, dirnames, filenames in os.walk(root):
                dirnames.sort()
                filenames.sort()
                current = Path(dirpath)
                if current != root and is_game_directory(current):
                    maybe_add(current)
                    dirnames[:] = []
                    continue
                for fname in filenames:
                    if fname.lower().endswith(".zip"):
                        cand = current / fname
                        if cand.is_file():
                            maybe_add(cand)
        else:
            for child in sorted(root.iterdir(), key=lambda p: p.name.lower()):
                if child.is_file() and child.suffix.lower() == ".zip":
                    maybe_add(child)
                elif is_game_directory(child):
                    maybe_add(child)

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


def resolve_effective_ticks(ticks: int | None, enter_gameplay: bool) -> int:
    """Resolves `--ticks` matching `wolf-cli`'s default (`1800` for `--enter-gameplay`, else `300`)."""
    if ticks is not None:
        return ticks
    return DEFAULT_ENTER_GAMEPLAY_TICKS if enter_gameplay else DEFAULT_TICKS


def run_single_game(
    wolf_cli: Path,
    game_path: Path,
    idx: int,
    args: argparse.Namespace,
    frames_dir: Path | None,
) -> dict[str, Any]:
    started = time.monotonic()
    label = game_path.name
    effective_ticks = resolve_effective_ticks(args.ticks, bool(args.enter_gameplay))
    frame_path = (
        frames_dir / f"{idx:03d}_{sanitize_slug(game_path.stem)}.png"
        if frames_dir is not None
        else None
    )
    if frame_path is not None:
        frame_path.unlink(missing_ok=True)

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
    if args.input_script:
        cmd.extend(["--input-script", str(args.input_script)])
    if args.check_invariants:
        cmd.append("--check-invariants")
    if frame_path is not None:
        cmd.extend(["--dump-frame", str(frame_path)])
    if args.font:
        cmd.extend(["--font", str(args.font)])
    for key in args.dxa_key:
        cmd.extend(["--dxa-key", key])

    entry: dict[str, Any] = {
        "label": label,
        "path": str(game_path),
        "elapsed_secs": 0.0,
        "timed_out": False,
        "runner_error": None,
        "boot_ok": False,
        "completed_cleanly": False,
        "invariants_passed": None,
        "vfs_hint": "",
        "active_map_id": None,
        "ticks_completed": 0,
        "ticks_requested": effective_ticks,
        "boot_error": None,
        "step_error": None,
        "diagnostic_counts": {},
        "logic_hazards": {},
        "missing_assets": {},
        "unsupported_signals": {},
        "other_warnings": {},
        "stuck_reports_count": 0,
        "stuck_logic_hazard_events": 0,
        "frame_stats": None,
        "frame_warnings": [],
        "audit_failures": [],
    }

    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=args.timeout_secs,
            check=False,
        )
    except subprocess.TimeoutExpired:
        entry["timed_out"] = True
        entry["runner_error"] = f"boot-game timed out after {args.timeout_secs}s"
        entry["elapsed_secs"] = round(time.monotonic() - started, 3)
        return entry
    except OSError as exc:
        entry["runner_error"] = f"failed to execute wolf-cli: {exc}"
        entry["elapsed_secs"] = round(time.monotonic() - started, 3)
        return entry

    if not proc.stdout.strip():
        entry["runner_error"] = (
            proc.stderr.strip() or f"wolf-cli exited with code {proc.returncode} and empty stdout"
        )
        entry["elapsed_secs"] = round(time.monotonic() - started, 3)
        return entry

    try:
        boot_json = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        entry["runner_error"] = f"invalid JSON from wolf-cli: {exc}"
        entry["elapsed_secs"] = round(time.monotonic() - started, 3)
        return entry

    populate_from_boot_json(entry, boot_json, frame_path, args)

    if args.run_audit:
        audit_cmd = [str(wolf_cli), "audit-game", str(game_path), "--json"]
        for key in args.dxa_key:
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
        except (subprocess.TimeoutExpired, OSError, json.JSONDecodeError) as exc:
            entry["audit_failures"] = [f"audit-game error: {exc}"]

    entry["elapsed_secs"] = round(time.monotonic() - started, 3)
    return entry


def populate_from_boot_json(
    entry: dict[str, Any],
    boot: dict[str, Any],
    frame_path: Path | None,
    args: argparse.Namespace,
) -> None:
    entry["label"] = boot.get("label") or entry["label"]
    entry["vfs_hint"] = boot.get("vfs_hint") or ""
    entry["boot_ok"] = bool(boot.get("boot_ok", False))
    entry["boot_error"] = boot.get("boot_error")
    entry["step_error"] = boot.get("step_error")
    entry["active_map_id"] = boot.get("active_map_id")
    effective_ticks = resolve_effective_ticks(args.ticks, bool(args.enter_gameplay))
    entry["ticks_completed"] = int(boot.get("ticks_completed", 0))
    entry["ticks_requested"] = int(boot.get("ticks_requested", effective_ticks))
    exit_requested = bool(boot.get("exit_requested", False))
    entry["completed_cleanly"] = (
        entry["boot_ok"]
        and entry["step_error"] is None
        and (entry["ticks_completed"] == entry["ticks_requested"] or exit_requested)
    )

    invariants = boot.get("invariants") or {}
    if args.check_invariants:
        inv_violation_count = sum(
            len(invariants.get(k) or [])
            for k in (
                "passive_boot_progress_saves",
                "raw_control_code_leaks",
                "camera_bounds_violations",
                "stationary_npc_flickers",
                "offscreen_builtin_ui_leaks",
                "black_gameplay_frames",
                "no_file_text_leaks",
                "fatal_vm_aborts",
                "missing_inline_icons",
                "overlapping_text_collisions",
            )
        )
        entry["invariants_passed"] = inv_violation_count == 0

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
) -> dict[str, Any]:
    total = len(games)
    boot_ok = sum(1 for g in games if g["boot_ok"])
    clean_ok = sum(1 for g in games if g["completed_cleanly"])
    inv_checked = bool(args.check_invariants)
    inv_ok = sum(1 for g in games if g["invariants_passed"] is True)
    timeouts = sum(1 for g in games if g["timed_out"])
    runner_errors = sum(1 for g in games if g["runner_error"])
    stuck_games = sum(1 for g in games if g["stuck_reports_count"] > 0)
    stuck_total = sum(int(g["stuck_reports_count"]) for g in games)

    logic_hazards = aggregate_signal_table(games, "logic_hazards")
    missing_assets = aggregate_signal_table(games, "missing_assets")
    unsupported = aggregate_signal_table(games, "unsupported_signals")
    other_warnings = aggregate_signal_table(games, "other_warnings")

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
    effective_ticks = resolve_effective_ticks(args.ticks, bool(args.enter_gameplay))
    denom = max(1, total)
    return {
        "schema_version": SCHEMA_VERSION,
        "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "corpus_dirs": [str(p) for p in corpus_dirs],
        "options": {
            "ticks": effective_ticks,
            "mode": args.mode,
            "enter_gameplay": bool(args.enter_gameplay),
            "input_script": args.input_script,
            "check_invariants": inv_checked,
            "stuck_ticks": args.stuck_ticks,
            "dump_frames": not args.no_dump_frames,
            "black_threshold": args.black_threshold,
            "white_threshold": args.white_threshold,
            "run_audit": bool(args.run_audit),
        },
        "elapsed_secs": round(elapsed_total, 3),
        "totals": {
            "games_total": total,
            "boot_ok_count": boot_ok,
            "completed_cleanly_count": clean_ok,
            "invariants_checked": inv_checked,
            "invariants_ok_count": inv_ok if inv_checked else None,
            "boot_pass_rate_pct": round(boot_ok * 100.0 / denom, 2) if total else 0.0,
            "clean_pass_rate_pct": round(clean_ok * 100.0 / denom, 2) if total else 0.0,
            "timeout_count": timeouts,
            "runner_error_count": runner_errors,
            "stuck_games_count": stuck_games,
            "stuck_reports_total": stuck_total,
            "logic_hazard_unique_codes": len(logic_hazards),
            "logic_hazard_total_hits": sum(r["total_hits"] for r in logic_hazards),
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
        "logic_hazards": logic_hazards,
        "missing_assets": missing_assets,
        "unsupported_signals": unsupported,
        "other_warnings": other_warnings,
        "frame_warnings": frame_warnings,
        "games": games,
    }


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
        f"- **Corpus Dirs**: {', '.join(f'`{d}`' for d in summary['corpus_dirs'])}",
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

    if t["invariants_checked"]:
        lines.insert(
            13,
            f"| Invariants passed | {t['invariants_ok_count']}/{t['games_total']} |",
        )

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
            "| Game | VFS | Status | Ticks | Map | Stuck | LogicHazards | MissingAssets | Unsupported | OtherDiag | Frame |",
            "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |",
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
        lines.append(
            f"| `{_md_escape(g['label'], 56)}` | `{_md_escape(g['vfs_hint'] or '-', 20)}` | "
            f"{status} | {g['ticks_completed']}/{g['ticks_requested']} | {map_col} | "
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
        required=True,
        help="Directory (or single .zip) containing WOLF games; repeatable.",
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
        help="Case-insensitive substring filter on game filename/directory name.",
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
            "Ticks per game for `wolf-cli boot-game` "
            f"(default: {DEFAULT_TICKS}, or {DEFAULT_ENTER_GAMEPLAY_TICKS} when --enter-gameplay is set)."
        ),
    )
    parser.add_argument(
        "--mode",
        choices=("compat", "strict"),
        default="compat",
        help="Execution mode for `wolf-cli boot-game` (default: compat).",
    )
    parser.add_argument(
        "--enter-gameplay",
        action="store_true",
        help="Forward --enter-gameplay to `wolf-cli boot-game`.",
    )
    parser.add_argument(
        "--input-script",
        default=None,
        help="Optional scripted input sequence forwarded to `wolf-cli boot-game --input-script`.",
    )
    parser.add_argument(
        "--check-invariants",
        action="store_true",
        help="Forward --check-invariants to `wolf-cli boot-game`.",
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
        help="Also run `wolf-cli audit-game --json` per game to collect static parse failures.",
    )
    parser.add_argument(
        "--font",
        default=None,
        help="Optional fallback TTF/TTC font path forwarded to `wolf-cli boot-game --font`.",
    )
    parser.add_argument(
        "--dxa-key",
        action="append",
        default=[],
        help="Optional custom DXA v8 key string forwarded to `wolf-cli`; repeatable.",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=max(1, min(4, os.cpu_count() or 1)),
        help="Number of concurrent `wolf-cli` worker processes (default: min(4, cpu_count)).",
    )
    parser.add_argument(
        "--timeout-secs",
        type=int,
        default=120,
        help="Per-game subprocess timeout in seconds (default: 120).",
    )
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
        help="Optional CI gate: exit non-zero if logic_hazard_total_hits > MAX_LOGIC_HAZARDS.",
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
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    args.ticks = resolve_effective_ticks(args.ticks, bool(args.enter_gameplay))

    corpus_dirs = [Path(d) for d in args.corpus_dir]
    wolf_cli = resolve_wolf_cli(args.wolf_cli, args.build)
    games = discover_games(
        corpus_dirs,
        recursive=args.recursive,
        dedupe_by_name=args.dedupe_by_name,
        name_filter=args.filter,
    )
    if args.limit is not None:
        games = games[: max(0, args.limit)]
    if not games:
        print("error: no WOLF games (.zip or game directories) discovered", file=sys.stderr)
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
    results: list[dict[str, Any]] = []
    workers = max(1, args.jobs)
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        futures = [
            pool.submit(run_single_game, wolf_cli, game_path, idx, args, frames_dir)
            for idx, game_path in enumerate(games)
        ]
        for fut in futures:
            results.append(fut.result())

    results.sort(key=lambda r: r["label"].lower())
    elapsed_total = time.monotonic() - started
    summary = build_summary(results, args, corpus_dirs, elapsed_total)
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

    failed_gate = False
    if args.min_boot_rate is not None and totals["boot_pass_rate_pct"] < args.min_boot_rate:
        print(
            f"gate failed: boot_pass_rate_pct {totals['boot_pass_rate_pct']:.2f}% < {args.min_boot_rate:.2f}%",
            file=sys.stderr,
        )
        failed_gate = True
    if (
        args.max_logic_hazards is not None
        and totals["logic_hazard_total_hits"] > args.max_logic_hazards
    ):
        print(
            f"gate failed: logic_hazard_total_hits {totals['logic_hazard_total_hits']} > {args.max_logic_hazards}",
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

    return 1 if failed_gate else 0


if __name__ == "__main__":
    raise SystemExit(main())
