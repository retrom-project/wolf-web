#!/usr/bin/env python3
"""Multi-generation WOLF corpus manifest discovery, initialization, and filtering.

Pure Python stdlib module powering `scripts/corpus_regression.py` (`wolf-corpus-manifest/v1`).
Matches `crates/wolf-cli/src/mount/discovery.rs` ASCII case-insensitive layout rules so
`.zip` archives and unpacked game directories are discovered identically across Rust and Python.
"""

from __future__ import annotations

import concurrent.futures
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import subprocess
from typing import Any
import unicodedata

MANIFEST_SCHEMA_VERSION = "wolf-corpus-manifest/v1"

GENERATION_BUCKETS: tuple[str, ...] = (
    "G1-Classic2x",
    "G2-MultiCJK2x",
    "G3-Early3x",
    "G4-WolfCrypt35",
    "G5-ProChaCha",
    "Unknown",
)
VALID_BUCKET_FILTERS: tuple[str, ...] = (*GENERATION_BUCKETS, "HeavyMedia")
VALID_TIERS: tuple[str, ...] = ("canary", "full")

_ENCODING_ALIASES: dict[str, str] = {
    "auto": "auto",
    "utf8": "utf8",
    "utf-8": "utf8",
    "utf_8": "utf8",
    "cp932": "cp932",
    "sjis": "cp932",
    "shift-jis": "cp932",
    "shift_jis": "cp932",
    "gbk": "gbk",
    "big5": "big5",
    "cp1252": "cp1252",
    "windows-1252": "cp1252",
}

_ROOT_MARKER_FILES = frozenset({"data.wolf", "game.dat", "game.exe", "gamepro.exe"})
_ASCII_SAFE_STEM_RE = re.compile(r"^[A-Za-z0-9 ._~()'!+-]+$")
_NON_SLUG_RE = re.compile(r"[^A-Za-z0-9._-]+")
_NON_ALNUM_RE = re.compile(r"[^A-Za-z0-9]+")


@dataclass(frozen=True)
class GameWaivers:
    allowed_logic_hazards: tuple[str, ...] = ()
    allowed_invariants: tuple[str, ...] = ()
    notes: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "allowed_logic_hazards": list(self.allowed_logic_hazards),
            "allowed_invariants": list(self.allowed_invariants),
            "notes": self.notes,
        }


@dataclass(frozen=True)
class ManifestGame:
    game_id: str
    rel_path: str
    resolved_path: Path
    generation_bucket: str = "Unknown"
    has_heavy_media: bool = False
    inferred_encoding: str = "auto"
    media_summary: dict[str, Any] = field(default_factory=dict)
    canary: bool = False
    browser_canary: bool = False
    dxa_keys: tuple[str, ...] = ()
    encoding_override: str | None = None
    input_script: str | None = None
    ticks: int | None = None
    expected_map_id: int | None = None
    waivers: GameWaivers = field(default_factory=GameWaivers)


def default_media_summary() -> dict[str, Any]:
    return {
        "has_midi": False,
        "ogv_count": 0,
        "max_ogv_bytes": 0,
        "wolfx_font_count": 0,
        "prebundled_native_sav_count": 0,
    }


def normalize_media_summary(raw: Any) -> dict[str, Any]:
    if not isinstance(raw, dict):
        return default_media_summary()
    return {
        "has_midi": bool(raw.get("has_midi", False)),
        "ogv_count": max(0, int(raw.get("ogv_count", 0) or 0)),
        "max_ogv_bytes": max(0, int(raw.get("max_ogv_bytes", 0) or 0)),
        "wolfx_font_count": max(0, int(raw.get("wolfx_font_count", 0) or 0)),
        "prebundled_native_sav_count": max(
            0, int(raw.get("prebundled_native_sav_count", 0) or 0)
        ),
    }


def normalize_encoding_name(raw: Any) -> str:
    if not isinstance(raw, str):
        return "auto"
    key = raw.strip().lower()
    return _ENCODING_ALIASES.get(key, "auto")


def normalize_bucket_name(raw: Any) -> str:
    if isinstance(raw, str) and raw in GENERATION_BUCKETS:
        return raw
    return "Unknown"


def normalize_dxa_keys(raw: Any) -> tuple[str, ...]:
    if raw is None:
        return ()
    if isinstance(raw, str):
        stripped = raw.strip()
        return (stripped,) if stripped else ()
    if isinstance(raw, list):
        out: list[str] = []
        for item in raw:
            if not isinstance(item, str):
                raise ValueError(f"manifest dxa_key list entries must be strings, got {type(item).__name__}")
            stripped = item.strip()
            if stripped and stripped not in out:
                out.append(stripped)
        return tuple(out)
    raise ValueError(f"manifest dxa_key must be null, string, or list[str], got {type(raw).__name__}")


def _dir_contains_file_ci(directory: Path, expected_lower: str) -> bool:
    try:
        with os.scandir(directory) as it:
            for entry in it:
                try:
                    if entry.is_file(follow_symlinks=False) and entry.name.lower() == expected_lower:
                        return True
                except OSError:
                    continue
    except OSError:
        return False
    return False


def _data_dir_has_game_marker(data_dir: Path) -> bool:
    try:
        with os.scandir(data_dir) as it:
            for entry in it:
                try:
                    name_lower = entry.name.lower()
                    if entry.is_file(follow_symlinks=False):
                        if name_lower.endswith(".wolf"):
                            return True
                    elif entry.is_dir(follow_symlinks=False):
                        if name_lower == "basicdata" and _dir_contains_file_ci(
                            Path(entry.path), "game.dat"
                        ):
                            return True
                except OSError:
                    continue
    except OSError:
        return False
    return False


def is_game_directory(path: Path) -> bool:
    """Returns `True` if `path` matches any WOLF RPG Editor game root marker (ASCII case-insensitive).

    Mirrors `crates/wolf-cli/src/mount/discovery.rs`:
      - `Data.wolf`, `Game.dat`, `Game.exe`, `GamePro.exe`
      - `Data/BasicData.wolf` or any `Data/*.wolf`
      - `Data/BasicData/Game.dat`
      - `BasicData/Game.dat`
    """
    if not path.is_dir():
        return False
    data_dirs: list[Path] = []
    basic_data_dirs: list[Path] = []
    try:
        with os.scandir(path) as it:
            for entry in it:
                try:
                    name_lower = entry.name.lower()
                    if entry.is_file(follow_symlinks=False):
                        if name_lower in _ROOT_MARKER_FILES:
                            return True
                    elif entry.is_dir(follow_symlinks=False):
                        if name_lower == "data":
                            data_dirs.append(Path(entry.path))
                        elif name_lower == "basicdata":
                            basic_data_dirs.append(Path(entry.path))
                except OSError:
                    continue
    except OSError:
        return False

    if any(_dir_contains_file_ci(d, "game.dat") for d in basic_data_dirs):
        return True
    return any(_data_dir_has_game_marker(d) for d in data_dirs)


def _scan_dir(directory: Path, recursive: bool, out: list[Path]) -> None:
    try:
        children = sorted(directory.iterdir(), key=lambda p: (p.name.lower(), p.as_posix()))
    except OSError:
        return
    for child in children:
        if child.is_symlink():
            continue
        if child.is_file():
            if child.suffix.lower() == ".zip":
                out.append(child)
        elif child.is_dir():
            if is_game_directory(child):
                # Stop descending immediately once a game root directory is matched.
                out.append(child)
            elif recursive:
                _scan_dir(child, True, out)


def discover_targets(root: Path, recursive: bool = False) -> list[Path]:
    """Discovers `.zip` archives and unpacked WOLF game directories under `root`.

    Supports single `.zip` files, single unpacked game directories, mixed corpus directories,
    and optional recursive traversal that stops descending once a game root matches and skips
    symlinks. Returns deterministically sorted paths.
    """
    if not root.exists():
        raise FileNotFoundError(f"corpus directory not found: {root}")
    if root.is_file():
        return [root] if root.suffix.lower() == ".zip" else []
    if not root.is_dir():
        return []
    if is_game_directory(root):
        return [root]

    found: list[Path] = []
    _scan_dir(root, recursive, found)
    found.sort(key=lambda p: (p.name.lower(), p.as_posix()))
    return found


def compute_game_id(rel_path: str, used_ids: set[str], anonymize: bool = False) -> str:
    """Computes a collision-proof, ASCII-safe, OS-stable deterministic `game_id`.

    - Unicode NFC normalizes the relative POSIX path and hashes it with SHA-256.
    - When `anonymize=True`, produces `g-{sha256[:12]}`.
    - Pure ASCII unique stems keep a readable ASCII slug (appending `-{hash8}` on collision).
    - Non-ASCII / CJK / special-character stems produce `{ascii_prefix}_{hash8}` or
      `game_{hash8}` so pure-Japanese/CJK titles are 100% distinct and ASCII-safe.
    """
    norm_rel = unicodedata.normalize("NFC", rel_path.replace("\\", "/").lstrip("./"))
    digest = hashlib.sha256(norm_rel.encode("utf-8")).hexdigest()
    hash8 = digest[:8]
    hash12 = digest[:12]

    if anonymize:
        candidate = f"g-{hash12}"
        suffix = 2
        while candidate in used_ids:
            candidate = f"g-{hash12}-{suffix}"
            suffix += 1
        used_ids.add(candidate)
        return candidate

    base_name = PurePosixPath(norm_rel).name or norm_rel or "game"
    stem = base_name[:-4] if base_name.lower().endswith(".zip") else base_name

    if stem and stem.isascii() and _ASCII_SAFE_STEM_RE.match(stem):
        slug = _NON_SLUG_RE.sub("_", stem).strip("._-")[:64]
        if slug:
            candidate = slug if slug not in used_ids else f"{slug}-{hash8}"
        else:
            candidate = f"game_{hash8}"
    else:
        ascii_prefix = _NON_ALNUM_RE.sub("_", stem).strip("_")[:40]
        candidate = f"{ascii_prefix}_{hash8}" if ascii_prefix else f"game_{hash8}"

    if candidate in used_ids:
        candidate = f"{candidate}_{hash12}"
    suffix = 2
    while candidate in used_ids:
        candidate = f"{candidate}_{suffix}"
        suffix += 1
    used_ids.add(candidate)
    return candidate


def _inspect_single_target(
    wolf_cli: Path,
    target: Path,
    dxa_keys: list[str],
    timeout_secs: int,
) -> dict[str, Any]:
    cmd = [str(wolf_cli), "inspect-game", str(target), "--json"]
    for key in dxa_keys:
        cmd.extend(["--dxa-key", key])
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            check=False,
        )
        if proc.stdout.strip():
            return json.loads(proc.stdout)
    except (subprocess.TimeoutExpired, OSError, json.JSONDecodeError):
        pass
    return {}


def _record_matches_selector(rec: dict[str, Any], needle_lower: str) -> bool:
    game_id = str(rec.get("game_id") or "").lower()
    rel_path = str(rec.get("path") or "").replace("\\", "/").lower()
    return needle_lower == game_id or needle_lower in game_id or needle_lower in rel_path


def _apply_init_canary_selection(
    records: list[dict[str, Any]],
    *,
    canary_per_bucket: int | None = None,
    browser_canary_per_bucket: int | None = None,
    canary_games: list[str] | None = None,
    browser_canary_games: list[str] | None = None,
) -> None:
    if canary_per_bucket is not None and canary_per_bucket < 0:
        raise ValueError(f"canary_per_bucket must be >= 0, got {canary_per_bucket}")
    if browser_canary_per_bucket is not None and browser_canary_per_bucket < 0:
        raise ValueError(
            f"browser_canary_per_bucket must be >= 0, got {browser_canary_per_bucket}"
        )

    explicit_canary = [
        s.strip().lower() for s in (canary_games or []) if isinstance(s, str) and s.strip()
    ]
    explicit_browser = [
        s.strip().lower()
        for s in (browser_canary_games or [])
        if isinstance(s, str) and s.strip()
    ]
    has_explicit = bool(explicit_canary or explicit_browser)

    eff_canary = (0 if has_explicit else 1) if canary_per_bucket is None else canary_per_bucket
    eff_browser = (
        (0 if has_explicit else min(1, eff_canary))
        if browser_canary_per_bucket is None
        else browser_canary_per_bucket
    )

    if eff_canary > 0:
        bucket_counts: dict[str, int] = {}
        for rec in records:
            bucket = str(rec.get("generation_bucket") or "Unknown")
            count = bucket_counts.get(bucket, 0)
            if count < eff_canary:
                rec["canary"] = True
                bucket_counts[bucket] = count + 1
        # Ensure orthogonal HeavyMedia cross-slice has at least one canary when present.
        has_heavy_any = any(bool(rec.get("has_heavy_media")) for rec in records)
        has_heavy_canary = any(
            bool(rec.get("has_heavy_media")) and bool(rec.get("canary")) for rec in records
        )
        if has_heavy_any and not has_heavy_canary:
            for rec in records:
                if rec.get("has_heavy_media"):
                    rec["canary"] = True
                    break

    if eff_browser > 0:
        browser_counts: dict[str, int] = {}
        # Prefer records already selected as native canaries first so subsets align cleanly.
        for prefer_canary in (True, False):
            for rec in records:
                if bool(rec.get("browser_canary")):
                    continue
                if bool(rec.get("canary")) != prefer_canary:
                    continue
                bucket = str(rec.get("generation_bucket") or "Unknown")
                count = browser_counts.get(bucket, 0)
                if count < eff_browser:
                    rec["browser_canary"] = True
                    browser_counts[bucket] = count + 1

    if explicit_canary:
        for rec in records:
            if any(_record_matches_selector(rec, needle) for needle in explicit_canary):
                rec["canary"] = True

    if explicit_browser:
        for rec in records:
            if any(_record_matches_selector(rec, needle) for needle in explicit_browser):
                rec["browser_canary"] = True


def init_manifest(
    wolf_cli: Path,
    corpus_dir: Path,
    out_path: Path | None = None,
    *,
    recursive: bool = False,
    dxa_keys: list[str] | None = None,
    anonymize: bool = False,
    jobs: int = 4,
    timeout_secs: int = 120,
    dedupe_by_name: bool = False,
    name_filter: str | None = None,
    limit: int | None = None,
    canary_per_bucket: int | None = None,
    browser_canary_per_bucket: int | None = None,
    canary_games: list[str] | None = None,
    browser_canary_games: list[str] | None = None,
) -> dict[str, Any]:
    """Scans `corpus_dir` with `wolf-cli inspect-game --json` and creates a portable manifest."""
    if canary_per_bucket is not None and canary_per_bucket < 0:
        raise ValueError(f"canary_per_bucket must be >= 0, got {canary_per_bucket}")
    if browser_canary_per_bucket is not None and browser_canary_per_bucket < 0:
        raise ValueError(
            f"browser_canary_per_bucket must be >= 0, got {browser_canary_per_bucket}"
        )
    corpus_root = corpus_dir.resolve()
    targets = discover_targets(corpus_root, recursive=recursive)
    filtered: list[Path] = []
    seen_names: set[str] = set()
    for target in targets:
        if name_filter and name_filter.lower() not in target.name.lower():
            continue
        if dedupe_by_name:
            norm_name = target.name.lower()
            if norm_name in seen_names:
                continue
            seen_names.add(norm_name)
        filtered.append(target)
    if limit is not None:
        filtered = filtered[: max(0, limit)]

    keys = list(dxa_keys or [])
    inspected: list[tuple[Path, dict[str, Any]]] = []
    workers = max(1, jobs)
    with concurrent.futures.ThreadPoolExecutor(max_workers=workers) as pool:
        future_map = {
            pool.submit(_inspect_single_target, wolf_cli, target, keys, timeout_secs): target
            for target in filtered
        }
        for fut in concurrent.futures.as_completed(future_map):
            target = future_map[fut]
            inspected.append((target, fut.result()))

    inspected.sort(key=lambda item: (item[0].name.lower(), item[0].as_posix()))

    used_ids: set[str] = set()
    records: list[dict[str, Any]] = []
    for target, report in inspected:
        resolved = target.resolve()
        if resolved == corpus_root:
            rel_path = "."
            id_basis = target.name
        else:
            rel_path = resolved.relative_to(corpus_root).as_posix()
            id_basis = rel_path

        game_id = compute_game_id(id_basis, used_ids, anonymize=anonymize)
        fp = report.get("fingerprint") if isinstance(report.get("fingerprint"), dict) else {}
        generation_bucket = normalize_bucket_name(fp.get("generation_bucket"))
        has_heavy_media = bool(fp.get("has_heavy_media", False))
        media_summary = normalize_media_summary(fp.get("media_summary"))
        inferred_encoding = normalize_encoding_name(report.get("effective_encoding"))

        records.append(
            {
                "game_id": game_id,
                "path": rel_path,
                "generation_bucket": generation_bucket,
                "has_heavy_media": has_heavy_media,
                "inferred_encoding": inferred_encoding,
                "media_summary": media_summary,
                "canary": False,
                "browser_canary": False,
                "dxa_key": None,
                "encoding_override": None,
                "input_script": None,
                "ticks": None,
                "expected_map_id": None,
                "waivers": {
                    "allowed_logic_hazards": [],
                    "allowed_invariants": [],
                    "notes": "",
                },
            }
        )

    _apply_init_canary_selection(
        records,
        canary_per_bucket=canary_per_bucket,
        browser_canary_per_bucket=browser_canary_per_bucket,
        canary_games=canary_games,
        browser_canary_games=browser_canary_games,
    )

    manifest: dict[str, Any] = {
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "anonymized": bool(anonymize),
        "games": records,
    }
    if out_path is not None:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(
            json.dumps(manifest, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
        )
    return manifest


def _resolve_manifest_entry_path(base_root: Path, rel_path: str) -> Path:
    if not isinstance(rel_path, str) or not rel_path.strip():
        raise ValueError("manifest game entry has empty path")
    posix = rel_path.replace("\\", "/")
    if posix.startswith("/") or re.match(r"^[A-Za-z]:/", posix):
        raise ValueError(f"manifest game path must be relative, got absolute path: {rel_path!r}")
    parts = PurePosixPath(posix).parts
    if ".." in parts:
        raise ValueError(f"manifest game path must not traverse parent directories: {rel_path!r}")
    return (base_root / Path(*parts)) if parts and parts != (".",) else base_root


def load_and_filter_manifest(
    manifest_path: Path,
    *,
    corpus_dir_override: Path | None = None,
    tier: str = "full",
    bucket: str | None = None,
    name_filter: str | None = None,
    limit: int | None = None,
) -> tuple[dict[str, Any], list[ManifestGame]]:
    """Loads, validates, resolves, and filters a `wolf-corpus-manifest/v1` JSON file."""
    if tier not in VALID_TIERS:
        raise ValueError(f"unsupported tier {tier!r}; expected one of {VALID_TIERS}")
    if bucket is not None and bucket not in VALID_BUCKET_FILTERS:
        raise ValueError(f"unsupported bucket {bucket!r}; expected one of {VALID_BUCKET_FILTERS}")

    raw = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("manifest root must be a JSON object")
    schema = raw.get("schema_version")
    if schema != MANIFEST_SCHEMA_VERSION:
        raise ValueError(
            f"unsupported manifest schema_version {schema!r} (expected {MANIFEST_SCHEMA_VERSION!r})"
        )
    raw_games = raw.get("games")
    if not isinstance(raw_games, list):
        raise ValueError("manifest 'games' must be a list")

    if corpus_dir_override is not None:
        base_root = corpus_dir_override
    elif isinstance(raw.get("corpus_root"), str) and raw["corpus_root"].strip():
        base_root = Path(raw["corpus_root"])
    else:
        base_root = manifest_path.resolve().parent

    seen_ids: set[str] = set()
    games: list[ManifestGame] = []
    canary_manifest_games = 0
    browser_canary_manifest_games = 0
    for idx, rec in enumerate(raw_games):
        if not isinstance(rec, dict):
            raise ValueError(f"manifest games[{idx}] must be an object")
        game_id = rec.get("game_id")
        if not isinstance(game_id, str) or not game_id.strip():
            raise ValueError(f"manifest games[{idx}] missing non-empty 'game_id'")
        if game_id in seen_ids:
            raise ValueError(f"duplicate game_id in manifest: {game_id!r}")
        seen_ids.add(game_id)

        rel_path = rec.get("path")
        resolved_path = _resolve_manifest_entry_path(base_root, rel_path)
        gen_bucket = normalize_bucket_name(rec.get("generation_bucket"))
        has_heavy_media = bool(rec.get("has_heavy_media", False))
        inferred_encoding = normalize_encoding_name(rec.get("inferred_encoding"))
        media_summary = normalize_media_summary(rec.get("media_summary"))
        canary = bool(rec.get("canary", False))
        browser_canary = bool(rec.get("browser_canary", False))
        if canary or browser_canary:
            canary_manifest_games += 1
        if browser_canary:
            browser_canary_manifest_games += 1
        dxa_keys = normalize_dxa_keys(rec.get("dxa_key"))

        enc_ovr_raw = rec.get("encoding_override")
        encoding_override = (
            normalize_encoding_name(enc_ovr_raw)
            if isinstance(enc_ovr_raw, str) and enc_ovr_raw.strip()
            else None
        )

        input_script_raw = rec.get("input_script")
        input_script = (
            input_script_raw.strip()
            if isinstance(input_script_raw, str) and input_script_raw.strip()
            else None
        )

        ticks_raw = rec.get("ticks")
        ticks = int(ticks_raw) if ticks_raw is not None else None
        if ticks is not None and ticks < 0:
            raise ValueError(f"manifest game {game_id!r} has negative ticks: {ticks}")

        expected_map_raw = rec.get("expected_map_id")
        expected_map_id = int(expected_map_raw) if expected_map_raw is not None else None

        waivers_raw = rec.get("waivers") if isinstance(rec.get("waivers"), dict) else {}
        allowed_lh = tuple(
            str(c).strip()
            for c in (waivers_raw.get("allowed_logic_hazards") or [])
            if isinstance(c, str) and c.strip()
        )
        allowed_inv = tuple(
            str(c).strip()
            for c in (waivers_raw.get("allowed_invariants") or [])
            if isinstance(c, str) and c.strip()
        )
        waiver_notes = str(waivers_raw.get("notes") or "")

        mg = ManifestGame(
            game_id=game_id,
            rel_path=str(rel_path).replace("\\", "/"),
            resolved_path=resolved_path,
            generation_bucket=gen_bucket,
            has_heavy_media=has_heavy_media,
            inferred_encoding=inferred_encoding,
            media_summary=media_summary,
            canary=canary,
            browser_canary=browser_canary,
            dxa_keys=dxa_keys,
            encoding_override=encoding_override,
            input_script=input_script,
            ticks=ticks,
            expected_map_id=expected_map_id,
            waivers=GameWaivers(
                allowed_logic_hazards=allowed_lh,
                allowed_invariants=allowed_inv,
                notes=waiver_notes,
            ),
        )

        if tier == "canary" and not (mg.canary or mg.browser_canary):
            continue
        if bucket is not None:
            if bucket == "HeavyMedia":
                if not mg.has_heavy_media:
                    continue
            elif mg.generation_bucket != bucket:
                continue
        if name_filter:
            needle = name_filter.lower()
            if (
                needle not in mg.game_id.lower()
                and needle not in mg.rel_path.lower()
                and needle not in mg.resolved_path.name.lower()
            ):
                continue

        games.append(mg)

    if limit is not None:
        games = games[: max(0, limit)]

    meta = {
        "schema_version": MANIFEST_SCHEMA_VERSION,
        "generated_at_utc": raw.get("generated_at_utc"),
        "anonymized": bool(raw.get("anonymized", False)),
        "base_root": base_root,
        "total_manifest_games": len(raw_games),
        "canary_manifest_games": canary_manifest_games,
        "browser_canary_manifest_games": browser_canary_manifest_games,
    }
    return meta, games
