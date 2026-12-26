#!/usr/bin/env python3
"""Sanitized baseline export, generation-bucket summaries, and dual-threshold diff gates.

Pure Python stdlib module powering `scripts/corpus_regression.py` (`wolf-corpus-baseline/v1`).

PRIVACY / ALLOWLIST INVARIANT:
`build_sanitized_baseline()` constructs every field strictly through an explicit field-by-field
allowlist of typed numeric, boolean, and allowlisted enum/code values. Host absolute paths,
`corpus_dirs`, `frame_path`, raw diagnostic `sample` strings, error stack traces, and free-form
waiver notes are NEVER written to baseline JSON files.
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
from pathlib import Path
import re
from typing import Any

from corpus_manifest import (
    GENERATION_BUCKETS,
    normalize_bucket_name,
    normalize_encoding_name,
    normalize_media_summary,
)

BASELINE_SCHEMA_VERSION = "wolf-corpus-baseline/v1"
BASELINE_DIFF_SCHEMA_VERSION = "wolf-corpus-baseline-diff/v1"

BOOT_INVARIANT_KEYS: tuple[str, ...] = (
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

STRESS_HARD_INVARIANT_KEYS: tuple[str, ...] = (
    "cutscene_input_leaks",
    "depth_order_violations",
    "solid_collision_violations",
    "unmasked_map_flashes",
    "missing_asset_violations",
    "raw_control_code_leaks",
    "black_gameplay_frames",
    "no_file_text_leaks",
    "missing_inline_icons",
    "overlapping_text_collisions",
)

BACKEND_RANK: dict[str, int] = {
    "WebGPU": 3,
    "WebGL2": 2,
    "Software2D": 1,
}
_BACKEND_CANONICAL: dict[str, str] = {
    "webgpu": "WebGPU",
    "webgl2": "WebGL2",
    "software2d": "Software2D",
}

DEFAULT_PERF_REGRESSION_PCT = 25.0
DEFAULT_PERF_MIN_DELTA_US = 50
DEFAULT_MEM_REGRESSION_PCT = 20.0
DEFAULT_MEM_MIN_DELTA_BYTES = 1_048_576  # 1 MiB

_CODE_RE = re.compile(r"^[A-Z][A-Z0-9_]{1,63}$")
_ALLOWED_BLANK_WARNINGS = frozenset({"black_frame", "white_frame"})
_ALLOWED_MODES = frozenset({"compat", "strict"})
_ALLOWED_TIERS = frozenset({"canary", "full"})
_ALLOWED_BUCKETS_OPT = frozenset((*GENERATION_BUCKETS, "HeavyMedia"))


def _non_neg_int(val: Any) -> int:
    if isinstance(val, bool):
        return int(val)
    try:
        n = int(val)
    except (TypeError, ValueError):
        return 0
    return max(0, n)


def _opt_non_neg_int(val: Any) -> int | None:
    if val is None:
        return None
    return _non_neg_int(val)


def _opt_int(val: Any) -> int | None:
    if val is None or isinstance(val, bool):
        return None
    try:
        return int(val)
    except (TypeError, ValueError):
        return None


def _non_neg_float(val: Any, digits: int = 3) -> float:
    if isinstance(val, bool):
        return float(int(val))
    try:
        f = float(val)
    except (TypeError, ValueError):
        return 0.0
    if f != f or f < 0.0:  # NaN or negative
        return 0.0
    return round(f, digits)


def _opt_non_neg_float(val: Any, digits: int = 3) -> float | None:
    if val is None:
        return None
    return _non_neg_float(val, digits)


def _canonical_backend(raw: Any) -> str | None:
    if not isinstance(raw, str):
        return None
    return _BACKEND_CANONICAL.get(raw.strip().lower())


def sanitize_code_counts(raw: Any) -> dict[str, int]:
    """Extracts strictly `{REGEX_VALIDATED_CODE: non_neg_int}` dropping any sample messages."""
    if not isinstance(raw, dict):
        return {}
    out: dict[str, int] = {}
    for code, val in sorted(raw.items()):
        if not isinstance(code, str) or not _CODE_RE.match(code):
            continue
        hits = _non_neg_int(val.get("hits", 0) if isinstance(val, dict) else val)
        if hits > 0:
            out[code] = hits
    return out


def sanitize_invariant_counts(raw: Any, allowed_keys: tuple[str, ...]) -> dict[str, int]:
    src = raw if isinstance(raw, dict) else {}
    return {k: _non_neg_int(src.get(k, 0)) for k in allowed_keys}


def sanitize_perf_metrics(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, dict) or not raw:
        return None
    tick = raw.get("vm_tick_us") if isinstance(raw.get("vm_tick_us"), dict) else {}
    peaks = raw.get("resource_peaks") if isinstance(raw.get("resource_peaks"), dict) else {}
    return {
        "vfs_mount_ms": _non_neg_float(raw.get("vfs_mount_ms", 0.0)),
        "font_load_ms": _non_neg_float(raw.get("font_load_ms", 0.0)),
        "db_parse_ms": _non_neg_float(raw.get("db_parse_ms", 0.0)),
        "vm_tick_us": {
            "count": _non_neg_int(tick.get("count", 0)),
            "mean_us": _non_neg_float(tick.get("mean_us", 0.0), digits=2),
            "p50_us": _non_neg_int(tick.get("p50_us", 0)),
            "p95_us": _non_neg_int(tick.get("p95_us", 0)),
            "p99_us": _non_neg_int(tick.get("p99_us", 0)),
            "max_us": _non_neg_int(tick.get("max_us", 0)),
        },
        "frame_dump_render_ms": _non_neg_float(raw.get("frame_dump_render_ms", 0.0)),
        "resource_peaks": {
            "vfs_decoded_bytes": _non_neg_int(peaks.get("vfs_decoded_bytes", 0)),
            "max_active_fibers": _non_neg_int(peaks.get("max_active_fibers", 0)),
            "max_picture_entries": _non_neg_int(peaks.get("max_picture_entries", 0)),
            "max_quad_count": _non_neg_int(peaks.get("max_quad_count", 0)),
            "peak_rss_bytes": _opt_non_neg_int(peaks.get("peak_rss_bytes")),
        },
    }


def sanitize_browser_metrics(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, dict) or not raw:
        return None
    return {
        "ok": bool(raw.get("ok", False)),
        "cold_start_to_first_frame_ms": _opt_non_neg_float(
            raw.get("cold_start_to_first_frame_ms"), digits=2
        ),
        "backend": _canonical_backend(raw.get("backend")),
        "device_recovery_count": _non_neg_int(raw.get("device_recovery_count", 0)),
        "fps": _non_neg_float(raw.get("fps", 0.0), digits=2),
        "avg_frame_ms": _non_neg_float(raw.get("avg_frame_ms", 0.0), digits=2),
        "p95_frame_ms": _non_neg_float(raw.get("p95_frame_ms", 0.0), digits=2),
        "texture_cache_used_bytes": _non_neg_int(raw.get("texture_cache_used_bytes", 0)),
        "texture_cache_eviction_count": _non_neg_int(raw.get("texture_cache_eviction_count", 0)),
        "atlas_active_pages": _non_neg_int(raw.get("atlas_active_pages", 0)),
        "atlas_utilization": min(1.0, _non_neg_float(raw.get("atlas_utilization", 0.0), digits=4)),
        "audio_underrun_count": _non_neg_int(raw.get("audio_underrun_count", 0)),
        "video_active_streams": _non_neg_int(raw.get("video_active_streams", 0)),
        "video_resident_bytes": _non_neg_int(raw.get("video_resident_bytes", 0)),
        "video_peak_resident_bytes": _non_neg_int(raw.get("video_peak_resident_bytes", 0)),
        "compat_cosmetic": _non_neg_int(raw.get("compat_cosmetic", 0)),
        "compat_asset_missing": _non_neg_int(raw.get("compat_asset_missing", 0)),
        "compat_logic_hazard": _non_neg_int(raw.get("compat_logic_hazard", 0)),
        "load_total_bytes": _non_neg_int(raw.get("load_total_bytes", 0)),
        "load_cache_hits": _non_neg_int(raw.get("load_cache_hits", 0)),
        "load_cache_misses": _non_neg_int(raw.get("load_cache_misses", 0)),
    }


def _median_int(values: list[int]) -> int | None:
    if not values:
        return None
    s = sorted(values)
    mid = len(s) // 2
    if len(s) % 2 == 1:
        return s[mid]
    return (s[mid - 1] + s[mid]) // 2


def compute_bucket_summary(games_by_id: dict[str, dict[str, Any]]) -> dict[str, dict[str, Any]]:
    """Computes generation-bucket summary (`G1`–`G5`, `Unknown`) plus `HeavyMedia` cross-slice."""
    buckets: dict[str, list[dict[str, Any]]] = {b: [] for b in (*GENERATION_BUCKETS, "HeavyMedia")}
    for rec in games_by_id.values():
        b = normalize_bucket_name(rec.get("generation_bucket"))
        buckets[b].append(rec)
        if rec.get("has_heavy_media"):
            buckets["HeavyMedia"].append(rec)

    out: dict[str, dict[str, Any]] = {}
    for bucket_name, items in buckets.items():
        total = len(items)
        boot_ok = sum(1 for r in items if r.get("boot_ok"))
        clean_ok = sum(1 for r in items if r.get("completed_cleanly"))
        stress_ran = [r for r in items if r.get("stress_ok") is not None]
        stress_ok = sum(1 for r in stress_ran if r.get("stress_ok") is True)
        browser_ran = [r for r in items if isinstance(r.get("browser_metrics"), dict)]
        browser_ok = sum(1 for r in browser_ran if r["browser_metrics"].get("ok") is True)
        p95_samples = [
            int(r["perf_metrics"]["vm_tick_us"]["p95_us"])
            for r in items
            if isinstance(r.get("perf_metrics"), dict)
            and isinstance(r["perf_metrics"].get("vm_tick_us"), dict)
            and int(r["perf_metrics"]["vm_tick_us"].get("count", 0)) > 0
        ]
        denom = max(1, total)
        out[bucket_name] = {
            "games_total": total,
            "boot_ok_count": boot_ok,
            "boot_pass_rate_pct": round(boot_ok * 100.0 / denom, 2) if total else 0.0,
            "completed_cleanly_count": clean_ok,
            "clean_pass_rate_pct": round(clean_ok * 100.0 / denom, 2) if total else 0.0,
            "stress_ran_count": len(stress_ran),
            "stress_ok_count": stress_ok,
            "browser_ran_count": len(browser_ran),
            "browser_ok_count": browser_ok,
            "median_p95_tick_us": _median_int(p95_samples),
            "max_p95_tick_us": max(p95_samples) if p95_samples else None,
        }
    return out


def build_sanitized_baseline(
    games: list[dict[str, Any]],
    options: dict[str, Any],
    *,
    generated_at_utc: str | None = None,
) -> dict[str, Any]:
    """Constructs a strictly allowlisted `wolf-corpus-baseline/v1` JSON object.

    Zero host filesystem paths, `corpus_dirs`, `frame_path`, diagnostic `sample` text,
    error tracebacks, or free-form notes can ever enter the returned dict.
    """
    mode = str(options.get("mode", "compat"))
    tier = str(options.get("tier", "full"))
    bucket = options.get("bucket")
    sanitized_options = {
        "ticks": _non_neg_int(options.get("ticks", 0)),
        "mode": mode if mode in _ALLOWED_MODES else "compat",
        "enter_gameplay": bool(options.get("enter_gameplay", False)),
        "check_invariants": bool(options.get("check_invariants", False)),
        "run_audit": bool(options.get("run_audit", False)),
        "run_stress": bool(options.get("run_stress", False)),
        "run_browser_canaries": bool(options.get("run_browser_canaries", False)),
        "tier": tier if tier in _ALLOWED_TIERS else "full",
        "bucket": bucket if bucket in _ALLOWED_BUCKETS_OPT else None,
        "anonymized": bool(options.get("anonymized", False)),
    }

    games_by_id: dict[str, dict[str, Any]] = {}
    for g in sorted(games, key=lambda item: str(item.get("game_id") or item.get("label") or "")):
        game_id = str(g.get("game_id") or g.get("label") or "unknown")
        logic_counts = sanitize_code_counts(g.get("logic_hazards"))
        waived_lh = set(g.get("waived_logic_hazards") or [])
        unwaived_lh = {k: v for k, v in logic_counts.items() if k not in waived_lh}
        missing_counts = sanitize_code_counts(g.get("missing_assets"))

        boot_inv_counts = sanitize_invariant_counts(
            g.get("boot_invariant_counts"), BOOT_INVARIANT_KEYS
        )
        boot_inv_total = sum(boot_inv_counts.values())

        stress_inv_counts = sanitize_invariant_counts(
            g.get("stress_hard_invariant_counts"), STRESS_HARD_INVARIANT_KEYS
        )
        stress_hard_total = sum(stress_inv_counts.values())

        blank_warnings = sorted(
            {
                str(w.get("warning_kind"))
                for w in (g.get("frame_warnings") or [])
                if isinstance(w, dict) and w.get("warning_kind") in _ALLOWED_BLANK_WARNINGS
            }
        )

        audit_failures_raw = g.get("audit_failures")
        audit_fail_count = (
            len(audit_failures_raw)
            if isinstance(audit_failures_raw, list)
            else _non_neg_int(audit_failures_raw)
        )
        audit_ok = g.get("audit_ok")
        if audit_ok is not None:
            audit_ok = bool(audit_ok)

        stress_ok = g.get("stress_ok")
        if stress_ok is not None:
            stress_ok = bool(stress_ok)

        expected_map_id = _opt_int(g.get("expected_map_id"))
        active_map_id = _opt_int(g.get("active_map_id"))
        expected_map_matched = (
            (active_map_id == expected_map_id) if expected_map_id is not None else None
        )

        games_by_id[game_id] = {
            "generation_bucket": normalize_bucket_name(g.get("generation_bucket")),
            "has_heavy_media": bool(g.get("has_heavy_media", False)),
            "media_summary": normalize_media_summary(g.get("media_summary")),
            "inferred_encoding": normalize_encoding_name(g.get("inferred_encoding")),
            "boot_ok": bool(g.get("boot_ok", False)),
            "completed_cleanly": bool(g.get("completed_cleanly", False)),
            "audit_ok": audit_ok,
            "audit_failures": audit_fail_count,
            "expected_map_id": expected_map_id,
            "active_map_id": active_map_id,
            "expected_map_matched": expected_map_matched,
            "stuck_reports_count": _non_neg_int(g.get("stuck_reports_count", 0)),
            "logic_hazard_counts": logic_counts,
            "unwaived_logic_hazard_counts": unwaived_lh,
            "missing_asset_counts": missing_counts,
            "boot_invariant_counts": boot_inv_counts,
            "boot_invariant_violations": boot_inv_total,
            "stress_ok": stress_ok,
            "stress_hard_invariant_counts": stress_inv_counts,
            "stress_hard_violations": stress_hard_total,
            "stress_flickers": _non_neg_int(g.get("stress_flickers", 0)),
            "blank_screen_warnings": blank_warnings,
            "perf_metrics": sanitize_perf_metrics(g.get("perf_metrics")),
            "stress_perf_metrics": sanitize_perf_metrics(g.get("stress_perf_metrics")),
            "browser_metrics": sanitize_browser_metrics(g.get("browser_metrics")),
        }

    return {
        "schema_version": BASELINE_SCHEMA_VERSION,
        "generated_at_utc": generated_at_utc
        or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "options": sanitized_options,
        "bucket_summary": compute_bucket_summary(games_by_id),
        "games": games_by_id,
    }


def load_baseline(path: Path) -> dict[str, Any]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("baseline file must be a JSON object")
    schema = raw.get("schema_version")
    if schema != BASELINE_SCHEMA_VERSION:
        raise ValueError(
            f"unsupported baseline schema_version {schema!r} (expected {BASELINE_SCHEMA_VERSION!r})"
        )
    if not isinstance(raw.get("games"), dict):
        raise ValueError("baseline 'games' must be a JSON object keyed by game_id")
    return raw


def _check_dual_threshold(
    base_val: int | float | None,
    cur_val: int | float | None,
    pct_threshold: float,
    min_delta: int | float,
) -> tuple[float, float] | None:
    """Returns `(delta, pct_increase)` iff BOTH relative % > threshold AND abs delta > min_delta."""
    if base_val is None or cur_val is None:
        return None
    delta = float(cur_val) - float(base_val)
    if delta <= float(min_delta):
        return None
    if float(base_val) <= 0.0:
        return (delta, 100.0)
    pct = (delta / float(base_val)) * 100.0
    if pct > float(pct_threshold):
        return (delta, round(pct, 2))
    return None


def _get_nested_int(obj: Any, *keys: str) -> int | None:
    cur = obj
    for k in keys:
        if not isinstance(cur, dict):
            return None
        cur = cur.get(k)
    return _opt_non_neg_int(cur)


def diff_against_baseline(
    current_baseline: dict[str, Any],
    saved_baseline: dict[str, Any],
    *,
    waivers_by_game: dict[str, dict[str, Any]] | None = None,
    perf_regression_pct: float = DEFAULT_PERF_REGRESSION_PCT,
    perf_min_delta_us: int = DEFAULT_PERF_MIN_DELTA_US,
    mem_regression_pct: float = DEFAULT_MEM_REGRESSION_PCT,
    mem_min_delta_bytes: int = DEFAULT_MEM_MIN_DELTA_BYTES,
) -> dict[str, Any]:
    """Diffs `current_baseline` against `saved_baseline` per `game_id`.

    - Subset runs (`--tier canary`, `--filter`, `--bucket`) record omitted baseline entries in
      `skipped_from_baseline` without erroring.
    - Compatibility hard regressions populate `compat_regressions`.
    - Dual-threshold performance/memory regressions populate `perf_regressions` (`PERF_REGRESSION`).
    """
    if saved_baseline.get("schema_version") != BASELINE_SCHEMA_VERSION:
        raise ValueError(
            f"unsupported baseline schema_version {saved_baseline.get('schema_version')!r}"
        )
    cur_games: dict[str, dict[str, Any]] = current_baseline.get("games") or {}
    base_games: dict[str, dict[str, Any]] = saved_baseline.get("games") or {}
    waivers_map = waivers_by_game or {}

    common_ids = sorted(set(cur_games) & set(base_games))
    new_games = sorted(set(cur_games) - set(base_games))
    skipped_from_baseline = sorted(set(base_games) - set(cur_games))

    compat_regressions: list[dict[str, Any]] = []
    perf_regressions: list[dict[str, Any]] = []

    def add_compat(
        game_id: str,
        kind: str,
        metric: str,
        baseline_val: Any,
        current_val: Any,
        detail: str,
    ) -> None:
        compat_regressions.append(
            {
                "game_id": game_id,
                "kind": kind,
                "metric": metric,
                "baseline": baseline_val,
                "current": current_val,
                "detail": detail,
            }
        )

    def add_perf(
        game_id: str,
        metric: str,
        baseline_val: Any,
        current_val: Any,
        delta: float,
        pct: float,
        unit: str,
    ) -> None:
        perf_regressions.append(
            {
                "game_id": game_id,
                "kind": "PERF_REGRESSION",
                "metric": metric,
                "baseline": baseline_val,
                "current": current_val,
                "delta": int(delta) if float(delta).is_integer() else round(delta, 2),
                "pct_increase": pct,
                "detail": f"{metric}: {baseline_val}{unit} -> {current_val}{unit} (+{int(delta)}{unit}, +{pct:.1f}%)",
            }
        )

    # Check explicit expected_map_id mismatches even for newly added games.
    for gid in new_games:
        cur = cur_games[gid]
        if cur.get("expected_map_id") is not None and cur.get("expected_map_matched") is False:
            add_compat(
                gid,
                "expected_map_mismatch",
                "expected_map_id",
                cur.get("expected_map_id"),
                cur.get("active_map_id"),
                f"expected map {cur.get('expected_map_id')} but landed on map {cur.get('active_map_id')}",
            )

    for gid in common_ids:
        cur = cur_games[gid]
        base = base_games[gid]
        waiver = waivers_map.get(gid) or {}
        waived_lh = set(waiver.get("allowed_logic_hazards") or [])
        waived_invs = set(waiver.get("allowed_invariants") or [])

        # 1. Boot & clean completion regressions
        if base.get("boot_ok") is True and cur.get("boot_ok") is False:
            add_compat(gid, "boot_regression", "boot_ok", True, False, "previously booting game failed boot")
        if base.get("completed_cleanly") is True and cur.get("completed_cleanly") is False:
            add_compat(
                gid,
                "clean_completion_regression",
                "completed_cleanly",
                True,
                False,
                "previously clean game failed to complete ticks cleanly",
            )

        # 2. Expected map ID mismatch
        if cur.get("expected_map_id") is not None and cur.get("expected_map_matched") is False:
            add_compat(
                gid,
                "expected_map_mismatch",
                "expected_map_id",
                cur.get("expected_map_id"),
                cur.get("active_map_id"),
                f"expected map {cur.get('expected_map_id')} but landed on map {cur.get('active_map_id')}",
            )

        # 3. Audit failures increase
        if cur.get("audit_ok") is not None and base.get("audit_ok") is not None:
            base_af = _non_neg_int(base.get("audit_failures", 0))
            cur_af = _non_neg_int(cur.get("audit_failures", 0))
            if cur_af > base_af or (base.get("audit_ok") is True and cur.get("audit_ok") is False):
                add_compat(
                    gid,
                    "audit_regression",
                    "audit_failures",
                    base_af,
                    cur_af,
                    f"audit failures increased {base_af} -> {cur_af}",
                )

        # 4. StuckDetector count increase
        base_stuck = _non_neg_int(base.get("stuck_reports_count", 0))
        cur_stuck = _non_neg_int(cur.get("stuck_reports_count", 0))
        if cur_stuck > base_stuck:
            add_compat(
                gid,
                "stuck_regression",
                "stuck_reports_count",
                base_stuck,
                cur_stuck,
                f"stuck_reports_count increased {base_stuck} -> {cur_stuck}",
            )

        # 5. Unwaived LogicHazard increases (raw counts always preserved in baseline)
        base_lh = base.get("logic_hazard_counts") or {}
        cur_lh = cur.get("logic_hazard_counts") or {}
        for code in sorted(cur_lh):
            if code in waived_lh:
                continue
            cur_cnt = _non_neg_int(cur_lh.get(code, 0))
            base_cnt = _non_neg_int(base_lh.get(code, 0))
            if cur_cnt > base_cnt:
                add_compat(
                    gid,
                    "logic_hazard_regression",
                    f"logic_hazard:{code}",
                    base_cnt,
                    cur_cnt,
                    f"unwaived LogicHazard {code} increased {base_cnt} -> {cur_cnt}",
                )

        # 6. All 10 Boot invariants
        base_bi = base.get("boot_invariant_counts") or {}
        cur_bi = cur.get("boot_invariant_counts") or {}
        for inv_key in BOOT_INVARIANT_KEYS:
            if inv_key in waived_invs or f"boot:{inv_key}" in waived_invs:
                continue
            b_cnt = _non_neg_int(base_bi.get(inv_key, 0))
            c_cnt = _non_neg_int(cur_bi.get(inv_key, 0))
            if c_cnt > b_cnt:
                add_compat(
                    gid,
                    "boot_invariant_regression",
                    f"boot:{inv_key}",
                    b_cnt,
                    c_cnt,
                    f"boot invariant {inv_key} increased {b_cnt} -> {c_cnt}",
                )

        # 7. All 10 Stress hard invariants
        if cur.get("stress_ok") is not None and base.get("stress_ok") is not None:
            base_si = base.get("stress_hard_invariant_counts") or {}
            cur_si = cur.get("stress_hard_invariant_counts") or {}
            any_unwaived_stress_inc = False
            any_waived_stress_inc = False
            for inv_key in STRESS_HARD_INVARIANT_KEYS:
                b_cnt = _non_neg_int(base_si.get(inv_key, 0))
                c_cnt = _non_neg_int(cur_si.get(inv_key, 0))
                if c_cnt > b_cnt:
                    if inv_key in waived_invs or f"stress:{inv_key}" in waived_invs:
                        any_waived_stress_inc = True
                    else:
                        any_unwaived_stress_inc = True
                        add_compat(
                            gid,
                            "stress_invariant_regression",
                            f"stress:{inv_key}",
                            b_cnt,
                            c_cnt,
                            f"stress hard invariant {inv_key} increased {b_cnt} -> {c_cnt}",
                        )
            if (
                base.get("stress_ok") is True
                and cur.get("stress_ok") is False
                and not any_unwaived_stress_inc
                and not any_waived_stress_inc
            ):
                add_compat(
                    gid,
                    "stress_regression",
                    "stress_ok",
                    True,
                    False,
                    "stress-game previously passed but failed",
                )

        # 8. Blank-screen warnings added
        base_blank = set(base.get("blank_screen_warnings") or [])
        cur_blank = set(cur.get("blank_screen_warnings") or [])
        for warn_kind in sorted(cur_blank - base_blank):
            if warn_kind in waived_invs:
                continue
            add_compat(
                gid,
                "blank_screen_regression",
                f"blank_screen:{warn_kind}",
                False,
                True,
                f"new blank-screen warning added: {warn_kind}",
            )

        # 9. Browser canary compat checks (backend downgrade & SAB audio underruns)
        base_bm = base.get("browser_metrics")
        cur_bm = cur.get("browser_metrics")
        if isinstance(base_bm, dict) and isinstance(cur_bm, dict):
            if base_bm.get("ok") is True and cur_bm.get("ok") is False:
                add_compat(
                    gid,
                    "browser_canary_regression",
                    "browser.ok",
                    True,
                    False,
                    "previously passing browser canary failed",
                )
            base_be = _canonical_backend(base_bm.get("backend"))
            cur_be = _canonical_backend(cur_bm.get("backend"))
            base_rank = BACKEND_RANK.get(base_be or "", 0)
            cur_rank = BACKEND_RANK.get(cur_be or "", 0)
            if base_rank > 0 and cur_rank > 0 and cur_rank < base_rank:
                add_compat(
                    gid,
                    "browser_backend_downgrade",
                    "browser.backend",
                    base_be,
                    cur_be,
                    f"browser renderer downgraded {base_be} -> {cur_be}",
                )
            base_und = _non_neg_int(base_bm.get("audio_underrun_count", 0))
            cur_und = _non_neg_int(cur_bm.get("audio_underrun_count", 0))
            if cur_und > base_und:
                add_compat(
                    gid,
                    "browser_audio_underrun_regression",
                    "browser.audio_underrun_count",
                    base_und,
                    cur_und,
                    f"browser SAB audio underruns increased {base_und} -> {cur_und}",
                )

        # 10. Performance & Memory dual-threshold checks (`PERF_REGRESSION`)
        base_p95 = _get_nested_int(base.get("perf_metrics"), "vm_tick_us", "p95_us")
        cur_p95 = _get_nested_int(cur.get("perf_metrics"), "vm_tick_us", "p95_us")
        hit = _check_dual_threshold(base_p95, cur_p95, perf_regression_pct, perf_min_delta_us)
        if hit is not None:
            add_perf(gid, "vm_tick_us.p95_us", base_p95, cur_p95, hit[0], hit[1], "us")

        base_vfs = _get_nested_int(base.get("perf_metrics"), "resource_peaks", "vfs_decoded_bytes")
        cur_vfs = _get_nested_int(cur.get("perf_metrics"), "resource_peaks", "vfs_decoded_bytes")
        hit = _check_dual_threshold(base_vfs, cur_vfs, mem_regression_pct, mem_min_delta_bytes)
        if hit is not None:
            add_perf(gid, "resource_peaks.vfs_decoded_bytes", base_vfs, cur_vfs, hit[0], hit[1], "B")

        base_rss = _get_nested_int(base.get("perf_metrics"), "resource_peaks", "peak_rss_bytes")
        cur_rss = _get_nested_int(cur.get("perf_metrics"), "resource_peaks", "peak_rss_bytes")
        hit = _check_dual_threshold(base_rss, cur_rss, mem_regression_pct, mem_min_delta_bytes)
        if hit is not None:
            add_perf(gid, "resource_peaks.peak_rss_bytes", base_rss, cur_rss, hit[0], hit[1], "B")

        if isinstance(base_bm, dict) and isinstance(cur_bm, dict):
            base_vpeak = _opt_non_neg_int(base_bm.get("video_peak_resident_bytes"))
            cur_vpeak = _opt_non_neg_int(cur_bm.get("video_peak_resident_bytes"))
            hit = _check_dual_threshold(
                base_vpeak, cur_vpeak, mem_regression_pct, mem_min_delta_bytes
            )
            if hit is not None:
                add_perf(
                    gid,
                    "browser.video.peakResidentBytes",
                    base_vpeak,
                    cur_vpeak,
                    hit[0],
                    hit[1],
                    "B",
                )

    return {
        "schema_version": BASELINE_DIFF_SCHEMA_VERSION,
        "compared_games": len(common_ids),
        "new_games": new_games,
        "skipped_from_baseline": skipped_from_baseline,
        "compat_regressions": compat_regressions,
        "perf_regressions": perf_regressions,
        "thresholds": {
            "perf_regression_pct": float(perf_regression_pct),
            "perf_min_delta_us": int(perf_min_delta_us),
            "mem_regression_pct": float(mem_regression_pct),
            "mem_min_delta_bytes": int(mem_min_delta_bytes),
        },
        "has_compat_regressions": len(compat_regressions) > 0,
        "has_perf_regressions": len(perf_regressions) > 0,
    }


def render_bucket_summary_markdown(bucket_summary: dict[str, Any]) -> list[str]:
    lines = [
        "## Generation-Bucket & HeavyMedia Summary",
        "",
        "| Bucket | Games | Boot Pass | Clean | Stress OK | Browser OK | Median P95 (µs) | Max P95 (µs) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]
    for bucket in (*GENERATION_BUCKETS, "HeavyMedia"):
        row = bucket_summary.get(bucket)
        if not isinstance(row, dict) or row.get("games_total", 0) == 0:
            continue
        total = row["games_total"]
        boot_col = f"{row['boot_ok_count']}/{total} ({row['boot_pass_rate_pct']:.1f}%)"
        clean_col = f"{row['completed_cleanly_count']}/{total} ({row['clean_pass_rate_pct']:.1f}%)"
        stress_col = (
            f"{row['stress_ok_count']}/{row['stress_ran_count']}"
            if row.get("stress_ran_count", 0) > 0
            else "-"
        )
        browser_col = (
            f"{row['browser_ok_count']}/{row['browser_ran_count']}"
            if row.get("browser_ran_count", 0) > 0
            else "-"
        )
        med = "-" if row.get("median_p95_tick_us") is None else str(row["median_p95_tick_us"])
        mx = "-" if row.get("max_p95_tick_us") is None else str(row["max_p95_tick_us"])
        lines.append(
            f"| `{bucket}` | {total} | {boot_col} | {clean_col} | {stress_col} | {browser_col} | {med} | {mx} |"
        )
    if len(lines) == 4:
        lines.append("| *(none)* | 0 | - | - | - | - | - | - |")
    lines.append("")
    return lines


def render_baseline_diff_markdown(diff: dict[str, Any]) -> list[str]:
    lines = [
        "## Baseline Diff Report",
        "",
        f"- **Compared games**: `{diff.get('compared_games', 0)}`",
        f"- **New games (not in baseline)**: `{len(diff.get('new_games') or [])}`",
        f"- **Skipped from baseline (subset run)**: `{len(diff.get('skipped_from_baseline') or [])}`",
        f"- **Compatibility hard regressions**: `{len(diff.get('compat_regressions') or [])}`",
        f"- **Performance/memory alerts (`PERF_REGRESSION`)**: `{len(diff.get('perf_regressions') or [])}`",
        "",
    ]
    compat = diff.get("compat_regressions") or []
    lines.extend(["### Compatibility Hard Regressions", ""])
    if compat:
        lines.extend(
            [
                "| Game ID | Kind | Metric | Baseline | Current | Detail |",
                "| --- | --- | --- | --- | --- | --- |",
            ]
        )
        for item in compat:
            lines.append(
                f"| `{item['game_id']}` | `{item['kind']}` | `{item['metric']}` | "
                f"`{item['baseline']}` | `{item['current']}` | {item['detail']} |"
            )
    else:
        lines.append("None.")
    lines.append("")

    perf = diff.get("perf_regressions") or []
    lines.extend(["### Performance & Memory Alerts (`PERF_REGRESSION`)", ""])
    if perf:
        lines.extend(
            [
                "| Game ID | Metric | Baseline | Current | Delta | Increase |",
                "| --- | --- | ---: | ---: | ---: | ---: |",
            ]
        )
        for item in perf:
            lines.append(
                f"| `{item['game_id']}` | `{item['metric']}` | {item['baseline']} | "
                f"{item['current']} | +{item['delta']} | +{item['pct_increase']:.1f}% |"
            )
    else:
        lines.append("None.")
    lines.append("")
    return lines
