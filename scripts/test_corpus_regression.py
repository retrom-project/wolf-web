#!/usr/bin/env python3
"""Unit tests for `scripts/corpus_regression.py` (pure Python stdlib)."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import stat
import struct
import sys
import tempfile
import unittest
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import corpus_regression as cr


def make_test_png(width: int, height: int, rgba: tuple[int, int, int, int], filt: int = 0) -> bytes:
    r, g, b, a = rgba
    pixel = bytes([r, g, b, a])
    raw = bytearray()
    for y in range(height):
        raw.append(filt)
        if filt == 0:
            raw.extend(pixel * width)
        elif filt == 1:  # Sub filter: first pixel literal, rest 0 delta for solid image
            raw.extend(pixel)
            raw.extend(b"\x00" * ((width - 1) * 4))
        elif filt == 2:  # Up filter: row 0 literal, subsequent rows 0 delta
            if y == 0:
                raw.extend(pixel * width)
            else:
                raw.extend(b"\x00" * (width * 4))
        else:
            raise ValueError(f"unsupported test filter {filt}")

    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(raw), 6)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


class CorpusRegressionTests(unittest.TestCase):
    def test_png_analyzer_detects_black_white_and_colorful_frames(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            black_png = root / "black.png"
            white_png = root / "white.png"
            color_png = root / "color.png"

            black_png.write_bytes(make_test_png(16, 12, (0, 0, 0, 255), filt=0))
            white_png.write_bytes(make_test_png(16, 12, (255, 255, 255, 255), filt=1))
            color_png.write_bytes(make_test_png(16, 12, (40, 120, 210, 255), filt=2))

            bs = cr.analyze_png_frame(black_png)
            self.assertAlmostEqual(bs.black_ratio, 1.0)
            self.assertAlmostEqual(bs.white_ratio, 0.0)
            self.assertEqual(bs.non_black_pixels, 0)

            ws = cr.analyze_png_frame(white_png)
            self.assertAlmostEqual(ws.white_ratio, 1.0)
            self.assertAlmostEqual(ws.black_ratio, 0.0)

            cs = cr.analyze_png_frame(color_png)
            self.assertAlmostEqual(cs.black_ratio, 0.0)
            self.assertAlmostEqual(cs.white_ratio, 0.0)
            self.assertEqual(cs.non_black_pixels, 16 * 12)

    def test_populate_and_aggregate_logic_hazards_unsupported_and_frame_warnings(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            white_png = root / "white_frame.png"
            white_png.write_bytes(make_test_png(8, 8, (254, 255, 253, 255)))

            args = argparse.Namespace(
                ticks=300,
                mode="compat",
                enter_gameplay=False,
                input_script=None,
                check_invariants=True,
                stuck_ticks=120,
                no_dump_frames=False,
                black_threshold=0.98,
                white_threshold=0.98,
                run_audit=False,
            )

            entry = {
                "label": "GameA.zip",
                "path": "/corpus/GameA.zip",
                "elapsed_secs": 0.5,
                "timed_out": False,
                "runner_error": None,
                "boot_ok": False,
                "completed_cleanly": False,
                "invariants_passed": None,
                "vfs_hint": "",
                "active_map_id": None,
                "ticks_completed": 0,
                "ticks_requested": 300,
                "boot_error": None,
                "step_error": None,
                "diagnostic_counts": {},
                "logic_hazards": {},
                "unsupported_signals": {},
                "stuck_reports_count": 0,
                "stuck_logic_hazard_events": 0,
                "frame_stats": None,
                "frame_warnings": [],
                "audit_failures": [],
            }
            boot_json = {
                "label": "GameA.zip",
                "vfs_hint": "V3_50",
                "boot_ok": True,
                "boot_error": None,
                "step_error": None,
                "ticks_requested": 300,
                "ticks_completed": 300,
                "active_map_id": 2,
                "dumped_frame": str(white_png),
                "diagnostic_counts": {
                    "[MISSING_COMMON_EVENT] op=210 missing CE 99": 3,
                    "[MISSING_MAP_EVENT_PAGE] op=210 missing page": 1,
                    "[DB_250_READONLY_BANK] op=250 write UDB": 2,
                    "[UNSUPPORTED_ROUTE_OPCODE] route op 42": 5,
                    "[XY_256_UNSUPPORTED_STRING_XY] string xy": 2,
                },
                "stuck_reports": [
                    {
                        "severity": "stuck",
                        "render": {"black_screen": False},
                        "recent_events": [
                            {
                                "kind": "compat_logic_hazard",
                                "repeat_count": 2,
                                "detail": "MISSING_COMMON_EVENT: op=210",
                            }
                        ],
                    }
                ],
                "invariants": {},
            }

            cr.populate_from_boot_json(entry, boot_json, white_png, args)
            summary = cr.build_summary([entry], args, [root], 1.2)
            md = cr.render_markdown_summary(summary)

            self.assertEqual(summary["totals"]["boot_ok_count"], 1)
            self.assertEqual(summary["totals"]["boot_pass_rate_pct"], 100.0)
            self.assertEqual(summary["totals"]["stuck_games_count"], 1)
            # Same MISSING_COMMON_EVENT in both diagnostic_counts (3) and stuck recent_events (2)
            # must not double-count; total stays max(3, 2) + 1 (MISSING_MAP_EVENT_PAGE) + 2 (DB_250_READONLY_BANK)
            # + 5 (UNSUPPORTED_ROUTE_OPCODE, upgraded to LogicHazard) == 11.
            self.assertEqual(summary["totals"]["logic_hazard_total_hits"], 11)
            self.assertEqual(summary["totals"]["logic_hazard_unique_codes"], 4)
            self.assertEqual(entry["stuck_logic_hazard_events"], 2)
            self.assertEqual(summary["totals"]["unsupported_total_hits"], 7)  # 5 + 2
            self.assertEqual(summary["totals"]["white_frame_games_count"], 1)
            self.assertEqual(summary["totals"]["black_frame_games_count"], 0)
            self.assertEqual(summary["totals"]["black_or_white_frame_games_count"], 1)
            self.assertIn("MISSING_COMMON_EVENT", md)
            self.assertIn("UNSUPPORTED_ROUTE_OPCODE", md)
            self.assertIn("white_frame", md)

    def test_discover_games_handles_non_zip_file_and_broken_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Alpha.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            readme = root / "README.txt"
            readme.write_text("not a zip", encoding="utf-8")
            unpacked = root / "BetaGame"
            (unpacked / "Data" / "BasicData").mkdir(parents=True)
            (unpacked / "Data" / "BasicData" / "Game.dat").write_bytes(b"stub")
            (root / "NotAGame").mkdir()
            nested = root / "nested"
            nested.mkdir()
            (nested / "Gamma.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            broken_zip = nested / "Broken.zip"
            os.symlink(nested / "does_not_exist.zip", broken_zip)

            # Passing a regular non-.zip file directly to --corpus-dir must not crash.
            self.assertEqual(cr.discover_games([readme]), [])
            # Passing a single .zip file directly works.
            self.assertEqual([p.name for p in cr.discover_games([root / "Alpha.zip"])], ["Alpha.zip"])
            # Non-recursive scan finds Alpha.zip and BetaGame without duplicates.
            found = cr.discover_games([root, root])
            self.assertEqual([p.name for p in found], ["Alpha.zip", "BetaGame"])
            # Recursive scan finds nested Gamma.zip while safely skipping broken symlink Broken.zip.
            rec = cr.discover_games([root], recursive=True)
            self.assertEqual([p.name for p in rec], ["Alpha.zip", "BetaGame", "Gamma.zip"])

    def test_stale_png_not_attached_on_failed_rerun_and_unlinked_before_spawn(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            frames_dir = root / "frames"
            frames_dir.mkdir()
            stale_png = frames_dir / "000_Broken.png"
            stale_png.write_bytes(make_test_png(16, 12, (20, 40, 60, 255)))

            args = argparse.Namespace(
                ticks=None,
                mode="compat",
                enter_gameplay=False,
                input_script=None,
                check_invariants=False,
                stuck_ticks=600,
                no_dump_frames=False,
                black_threshold=0.98,
                white_threshold=0.98,
                run_audit=False,
                font=None,
                dxa_key=[],
                timeout_secs=30,
            )

            # 1. `populate_from_boot_json` must ignore stale `frame_path` when `dumped_frame` is None.
            entry: dict[str, object] = {
                "label": "Broken.zip",
                "path": str(root / "Broken.zip"),
                "elapsed_secs": 0.0,
                "timed_out": False,
                "runner_error": None,
                "boot_ok": False,
                "completed_cleanly": False,
                "invariants_passed": None,
                "vfs_hint": "",
                "active_map_id": None,
                "ticks_completed": 0,
                "ticks_requested": 300,
                "boot_error": None,
                "step_error": None,
                "diagnostic_counts": {},
                "logic_hazards": {},
                "unsupported_signals": {},
                "stuck_reports_count": 0,
                "stuck_logic_hazard_events": 0,
                "frame_stats": None,
                "frame_warnings": [],
                "audit_failures": [],
            }
            cr.populate_from_boot_json(
                entry,
                {
                    "label": "Broken.zip",
                    "boot_ok": False,
                    "boot_error": "invalid zip",
                    "dumped_frame": None,
                    "ticks_requested": 300,
                    "ticks_completed": 0,
                },
                stale_png,
                args,
            )
            self.assertIsNone(entry["frame_stats"])
            self.assertEqual(entry["frame_warnings"], [])

            # 2. `run_single_game` must unlink pre-existing stale frame before spawning `wolf-cli`.
            fake_cli = root / "fake_wolf_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json, sys\n"
                "print(json.dumps({'label': 'Broken.zip', 'boot_ok': False, "
                "'boot_error': 'corrupt', 'dumped_frame': None, "
                "'ticks_requested': 300, 'ticks_completed': 0}))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)

            res = cr.run_single_game(fake_cli, root / "Broken.zip", 0, args, frames_dir)
            self.assertFalse(stale_png.exists())
            self.assertFalse(res["boot_ok"])
            self.assertIsNone(res["frame_stats"])

    def test_enter_gameplay_defaults_to_1800_ticks_and_respects_explicit_ticks(self) -> None:
        parser = cr.build_arg_parser()
        default_args = parser.parse_args(["--corpus-dir", "/tmp/x"])
        self.assertEqual(
            cr.resolve_effective_ticks(default_args.ticks, default_args.enter_gameplay),
            300,
        )
        gp_args = parser.parse_args(["--corpus-dir", "/tmp/x", "--enter-gameplay"])
        self.assertEqual(
            cr.resolve_effective_ticks(gp_args.ticks, gp_args.enter_gameplay),
            1800,
        )
        override_args = parser.parse_args(
            ["--corpus-dir", "/tmp/x", "--enter-gameplay", "--ticks", "750"]
        )
        self.assertEqual(
            cr.resolve_effective_ticks(override_args.ticks, override_args.enter_gameplay),
            750,
        )

        # Verify `run_single_game` forwards `--ticks 1800` when `--enter-gameplay` is set.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            argv_log = root / "argv.json"
            fake_cli = root / "capture_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                f"pathlib.Path({str(argv_log)!r}).write_text(json.dumps(sys.argv[1:]), encoding='utf-8')\n"
                "print(json.dumps({'label': 'G.zip', 'boot_ok': True, 'dumped_frame': None, "
                "'ticks_requested': 1800, 'ticks_completed': 1800}))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)
            res = cr.run_single_game(fake_cli, root / "G.zip", 0, gp_args, None)
            captured = json.loads(argv_log.read_text(encoding="utf-8"))
            self.assertIn("--enter-gameplay", captured)
            ticks_idx = captured.index("--ticks")
            self.assertEqual(captured[ticks_idx + 1], "1800")
            self.assertEqual(res["ticks_requested"], 1800)

    def test_max_frame_warnings_union_does_not_double_count_dual_black_white_game(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            white_png = root / "white.png"
            white_png.write_bytes(make_test_png(8, 8, (255, 255, 255, 255)))
            args = argparse.Namespace(
                ticks=300,
                mode="compat",
                enter_gameplay=False,
                input_script=None,
                check_invariants=True,
                stuck_ticks=120,
                no_dump_frames=False,
                black_threshold=0.98,
                white_threshold=0.98,
                run_audit=False,
            )
            entry: dict[str, object] = {
                "label": "DualWarn.zip",
                "path": "/corpus/DualWarn.zip",
                "elapsed_secs": 0.2,
                "timed_out": False,
                "runner_error": None,
                "boot_ok": False,
                "completed_cleanly": False,
                "invariants_passed": None,
                "vfs_hint": "",
                "active_map_id": None,
                "ticks_completed": 0,
                "ticks_requested": 300,
                "boot_error": None,
                "step_error": None,
                "diagnostic_counts": {},
                "logic_hazards": {},
                "unsupported_signals": {},
                "stuck_reports_count": 0,
                "stuck_logic_hazard_events": 0,
                "frame_stats": None,
                "frame_warnings": [],
                "audit_failures": [],
            }
            cr.populate_from_boot_json(
                entry,
                {
                    "label": "DualWarn.zip",
                    "boot_ok": True,
                    "dumped_frame": str(white_png),
                    "ticks_requested": 300,
                    "ticks_completed": 300,
                    "invariants": {"black_gameplay_frames": [{"tick": 50, "detail": "black"}]},
                },
                white_png,
                args,
            )
            summary = cr.build_summary([entry], args, [root], 0.5)
            self.assertEqual(summary["totals"]["black_frame_games_count"], 1)
            self.assertEqual(summary["totals"]["white_frame_games_count"], 1)
            # Single game triggering both black & white must count as 1, not 2.
            self.assertEqual(summary["totals"]["black_or_white_frame_games_count"], 1)

    def test_surfaces_all_warning_categories_and_enforces_missing_asset_gates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            game_zip = root / "Sample.zip"
            game_zip.write_bytes(b"PK\x05\x06" + b"\x00" * 18)

            fake_cli = root / "fake_cli_all_diags.py"
            payload = {
                "label": "Sample.zip",
                "vfs_hint": "V3_50",
                "boot_ok": True,
                "boot_error": None,
                "step_error": None,
                "ticks_requested": 300,
                "ticks_completed": 300,
                "active_map_id": 1,
                "dumped_frame": None,
                "diagnostic_counts": {
                    "[MISSING_SCENE_IMAGE] missing MaincharaChip/foo.png": 2,
                    "[MISSING_PICTURE_ASSET] missing Picture/bar.png": 1,
                    "[PRO_1000_INVALID_PATH] rejected bad path": 1,
                    "[SAVE_SLOT_PATCH_ONLY] refused Save/System.sav": 1,
                    "[XY_256_SKIPPED] skipped xy csv": 2,
                    "[UNKNOWN_CUSTOM_DIAG] unexpected diagnostic": 1,
                    "[AUDIO_COMPAT_DEGRADED] audio degraded": 1,
                    "[UNSUPPORTED_PARTY_MODE] party mode 99": 1,
                },
                "stuck_reports": [],
                "invariants": {},
            }
            fake_cli.write_text(
                f"#!{sys.executable}\nimport json\nprint(json.dumps({payload!r}))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)

            out_dir = root / "out"
            rc_fail = cr.main(
                [
                    "--corpus-dir",
                    str(root),
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--fail-on-missing-assets",
                ]
            )
            self.assertEqual(rc_fail, 1)

            rc_cap_fail = cr.main(
                [
                    "--corpus-dir",
                    str(root),
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--max-missing-assets",
                    "2",
                ]
            )
            self.assertEqual(rc_cap_fail, 1)

            rc_cap_ok = cr.main(
                [
                    "--corpus-dir",
                    str(root),
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--max-missing-assets",
                    "3",
                ]
            )
            self.assertEqual(rc_cap_ok, 0)

            summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
            md = (out_dir / "summary.md").read_text(encoding="utf-8")

            self.assertEqual(summary["totals"]["missing_asset_unique_codes"], 2)
            self.assertEqual(summary["totals"]["missing_asset_total_hits"], 3)
            self.assertEqual(summary["totals"]["missing_asset_games_count"], 1)
            self.assertEqual(summary["totals"]["logic_hazard_unique_codes"], 1)
            self.assertEqual(summary["totals"]["logic_hazard_total_hits"], 1)
            self.assertEqual(summary["totals"]["other_warning_unique_codes"], 5)
            self.assertEqual(summary["totals"]["other_warning_total_hits"], 6)

            for expected_code in (
                "MISSING_SCENE_IMAGE",
                "MISSING_PICTURE_ASSET",
                "PRO_1000_INVALID_PATH",
                "SAVE_SLOT_PATCH_ONLY",
                "XY_256_SKIPPED",
                "UNKNOWN_CUSTOM_DIAG",
                "AUDIO_COMPAT_DEGRADED",
                "UNSUPPORTED_PARTY_MODE",
            ):
                self.assertIn(expected_code, md)
            self.assertIn("## Ranked Missing-Asset Signals", md)
            self.assertIn("## Ranked Other Runtime Diagnostics", md)

    def test_diagnostic_risk_tables_match_rust_compat_degrade(self) -> None:
        # Pure media/asset missing codes belong strictly in ASSET_MISSING_CODES.
        for code in (
            "WORLD_MISSING_MEDIA_ASSET",
            "NATIVE_SAV_MISSING_PICTURE_ASSET",
            "WOLF_VIDEO_NOT_FOUND",
            "MISSING_PICTURE_ASSET",
            "MISSING_AUDIO_ASSET",
            "MISSING_SCENE_IMAGE",
            "MISSING_TRANSITION_MASK",
            "MISSING_FONT",
            "MISSING_INLINE_ICON",
            "MISSING_INLINE_IMAGE",
        ):
            self.assertIn(code, cr.ASSET_MISSING_CODES)
            self.assertNotIn(code, cr.LOGIC_HAZARD_CODES)

        # Data/CSV/Pro-copy missing targets belong strictly in LOGIC_HAZARD_CODES.
        for code in (
            "PRO_1000_COPY_MISSING_SOURCE",
            "IMPORT_DATABASE_MISSING_CSV",
            "XY_256_MISSING_CSV",
            "WORLD_COMPAT_DEGRADED",
        ):
            self.assertIn(code, cr.LOGIC_HAZARD_CODES)
            self.assertNotIn(code, cr.ASSET_MISSING_CODES)

        # UNSUPPORTED_TRANSITION_KIND is Cosmetic in Rust compat_degrade.rs (neither set).
        self.assertNotIn("UNSUPPORTED_TRANSITION_KIND", cr.LOGIC_HAZARD_CODES)
        self.assertNotIn("UNSUPPORTED_TRANSITION_KIND", cr.ASSET_MISSING_CODES)
        self.assertTrue(cr.ASSET_MISSING_CODES.isdisjoint(cr.LOGIC_HAZARD_CODES))


if __name__ == "__main__":
    unittest.main()
