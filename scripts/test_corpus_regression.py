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
import unicodedata
import unittest
from unittest import mock
import zlib

sys.path.insert(0, str(Path(__file__).resolve().parent))
import corpus_baseline as cb
import corpus_manifest as cm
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

    def test_is_game_directory_ascii_case_insensitive_all_eight_markers_and_stop_descent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            marker_layouts = [
                ("m1_data_wolf", [("dAtA.WoLf", b"x")]),
                ("m2_data_basicdata_wolf", [("DATA/BASICDATA.WOLF", b"x")]),
                ("m3_data_split_wolf", [("data/MapData.WOLF", b"x")]),
                ("m4_data_basicdata_gamedat", [("dAtA/bAsIcDaTa/GaMe.DaT", b"x")]),
                ("m5_basicdata_gamedat", [("basicdata/game.dat", b"x")]),
                ("m6_root_gamedat", [("GAME.DAT", b"x")]),
                ("m7_game_exe", [("game.EXE", b"x")]),
                ("m8_gamepro_exe", [("GamePro.exe", b"x")]),
            ]
            for name, files in marker_layouts:
                gdir = root / name
                for rel, data in files:
                    p = gdir / rel
                    p.parent.mkdir(parents=True, exist_ok=True)
                    p.write_bytes(data)
                # Nested zip inside a matched game directory MUST NOT be returned (stop descent).
                (gdir / "nested_backup.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
                self.assertTrue(cm.is_game_directory(gdir), f"expected game dir for {name}")

            empty_dir = root / "not_a_game"
            (empty_dir / "Data").mkdir(parents=True)
            (empty_dir / "Data" / "readme.txt").write_text("hi", encoding="utf-8")
            self.assertFalse(cm.is_game_directory(empty_dir))

            discovered = cm.discover_targets(root, recursive=True)
            self.assertEqual(
                sorted(p.name for p in discovered),
                sorted(name for name, _ in marker_layouts),
            )

    def test_compute_game_id_cjk_collision_proof_nfc_and_anonymize(self) -> None:
        jp_titles = [
            f"放浪者セレナ第{i}章.zip" for i in range(40)
        ] + [
            "魔界国フレルハデス～魔界の女を嫁にする!～.zip",
            "＃ないん・えいと.zip",
            "いぬこちゃんは見習い魔女.zip",
            "LiEat 1 繁體中文版 v1.06.zip",
            "dir_a/SameName.zip",
            "dir_b/SameName.zip",
        ]
        used: set[str] = set()
        ids = [cm.compute_game_id(t, used, anonymize=False) for t in jp_titles]
        self.assertEqual(len(ids), len(set(ids)), "all game_ids must be 100% distinct")
        for gid in ids:
            self.assertTrue(gid.isascii(), f"non-ASCII game_id: {gid}")
            self.assertRegex(gid, r"^[A-Za-z0-9._-]+$")
        # Duplicate ASCII stems across subdirs keep first clean slug and suffix second with -{hash8}.
        self.assertEqual(ids[-2], "SameName")
        self.assertRegex(ids[-1], r"^SameName-[0-9a-f]{8}$")

        # Unicode NFC vs NFD paths must hash identically.
        nfc = unicodedata.normalize("NFC", "ゲーム/ガ.zip")
        nfd = unicodedata.normalize("NFD", "ゲーム/ガ.zip")
        self.assertNotEqual(nfc, nfd)
        self.assertEqual(cm.compute_game_id(nfc, set()), cm.compute_game_id(nfd, set()))

        # Anonymize mode emits `g-{sha256[:12]}`.
        anon_used: set[str] = set()
        anon_ids = [cm.compute_game_id(t, anon_used, anonymize=True) for t in jp_titles[:5]]
        self.assertEqual(len(anon_ids), len(set(anon_ids)))
        for aid in anon_ids:
            self.assertRegex(aid, r"^g-[0-9a-f]{12}$")

    def test_init_manifest_filter_precedence_expected_map_and_waivers(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus"
            corpus.mkdir()
            (corpus / "Alpha.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            sub = corpus / "nested"
            sub.mkdir()
            (sub / "放浪者セレナ.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)

            argv_log = root / "invocations.jsonl"
            fake_cli = root / "fake_wolf_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                f"with open({str(argv_log)!r}, 'a', encoding='utf-8') as fh:\n"
                "    fh.write(json.dumps(args) + '\\n')\n"
                "subcmd = args[0]\n"
                "target = pathlib.Path(args[1]).name\n"
                "if subcmd == 'inspect-game':\n"
                "    is_serena = 'セレナ' in target\n"
                "    print(json.dumps({\n"
                "        'label': target,\n"
                "        'effective_encoding': 'Utf8' if is_serena else 'Cp932',\n"
                "        'fingerprint': {\n"
                "            'generation_bucket': 'G4-WolfCrypt35' if is_serena else 'G1-Classic2x',\n"
                "            'has_heavy_media': is_serena,\n"
                "            'media_summary': {'has_midi': False, 'ogv_count': 1 if is_serena else 0, 'max_ogv_bytes': 3_000_000 if is_serena else 0, 'wolfx_font_count': 0, 'prebundled_native_sav_count': 0}\n"
                "        }\n"
                "    }))\n"
                "elif subcmd == 'audit-game':\n"
                "    print(json.dumps({'failures': []}))\n"
                "elif subcmd == 'boot-game':\n"
                "    ticks = int(args[args.index('--ticks') + 1])\n"
                "    print(json.dumps({\n"
                "        'label': target, 'vfs_hint': 'V3_50', 'boot_ok': True,\n"
                "        'ticks_requested': ticks, 'ticks_completed': ticks,\n"
                "        'active_map_id': 7 if 'Alpha' in target else 3,\n"
                "        'dumped_frame': None,\n"
                "        'diagnostic_counts': {'[DB_250_OOB_READ] waived hazard': 2},\n"
                "        'invariants': {'raw_control_code_leaks': [{'tick': 1, 'detail': 'waived'}]},\n"
                "        'perf_metrics': {'vfs_mount_ms': 1.0, 'font_load_ms': 0.5, 'db_parse_ms': 0.8, 'vm_tick_us': {'count': ticks, 'mean_us': 80.0, 'p50_us': 70, 'p95_us': 100, 'p99_us': 120, 'max_us': 150}, 'frame_dump_render_ms': 0.0, 'resource_peaks': {'vfs_decoded_bytes': 4096, 'max_active_fibers': 2, 'max_picture_entries': 4, 'max_quad_count': 16, 'peak_rss_bytes': 16777216}}\n"
                "    }))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)

            manifest_path = root / "manifest.json"
            rc_init = cr.main(
                [
                    "--init-manifest",
                    str(manifest_path),
                    "--corpus-dir",
                    str(corpus),
                    "--recursive",
                    "--wolf-cli",
                    str(fake_cli),
                ]
            )
            self.assertEqual(rc_init, 0)
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            self.assertEqual(manifest["schema_version"], cm.MANIFEST_SCHEMA_VERSION)
            self.assertEqual(len(manifest["games"]), 2)
            for rec in manifest["games"]:
                self.assertFalse(rec["path"].startswith("/"))
                self.assertNotIn("..", rec["path"])

            # Enrich manifest with canary, overrides, expected_map_id, and waivers.
            for rec in manifest["games"]:
                if rec["path"] == "Alpha.zip":
                    rec["canary"] = True
                    rec["dxa_key"] = ["key_m1", "key_m2"]
                    rec["encoding_override"] = "gbk"
                    rec["input_script"] = "10:confirm:2"
                    rec["ticks"] = 450
                    rec["expected_map_id"] = 7
                    rec["waivers"] = {
                        "allowed_logic_hazards": ["DB_250_OOB_READ"],
                        "allowed_invariants": ["raw_control_code_leaks"],
                        "notes": "known upstream quirk",
                    }
                else:
                    rec["browser_canary"] = True
                    rec["dxa_key"] = "single_key"
                    rec["expected_map_id"] = 3
            manifest_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")

            # Bucket filter checks
            _, heavy = cm.load_and_filter_manifest(
                manifest_path, corpus_dir_override=corpus, bucket="HeavyMedia"
            )
            self.assertEqual(len(heavy), 1)
            self.assertEqual(heavy[0].generation_bucket, "G4-WolfCrypt35")

            # Validation rejects absolute paths, `..`, duplicate IDs, and bad schema.
            bad_path = root / "bad_manifest.json"
            bad_path.write_text(
                json.dumps(
                    {
                        "schema_version": cm.MANIFEST_SCHEMA_VERSION,
                        "games": [{"game_id": "x", "path": "/etc/passwd"}],
                    }
                ),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                cm.load_and_filter_manifest(bad_path)
            bad_path.write_text(
                json.dumps(
                    {
                        "schema_version": cm.MANIFEST_SCHEMA_VERSION,
                        "games": [{"game_id": "x", "path": "../escape.zip"}],
                    }
                ),
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                cm.load_and_filter_manifest(bad_path)

            # Run canary Alpha.zip via manifest (no explicit --ticks -> uses manifest ticks=450;
            # merges CLI --dxa-key + manifest dxa_key; propagates encoding_override=gbk & input_script;
            # waivers exempt gates while raw totals still record 2 logic hazards & 1 invariant violation!).
            argv_log.unlink(missing_ok=True)
            out_dir = root / "out_manifest"
            rc_run = cr.main(
                [
                    "--manifest",
                    str(manifest_path),
                    "--corpus-dir",
                    str(corpus),
                    "--filter",
                    "Alpha",
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--check-invariants",
                    "--run-audit",
                    "--dxa-key",
                    "key_cli",
                    "--max-logic-hazards",
                    "0",
                    "--max-invariant-violations",
                    "0",
                ]
            )
            self.assertEqual(rc_run, 0)
            calls = [json.loads(line) for line in argv_log.read_text(encoding="utf-8").splitlines()]
            audit_call = next(c for c in calls if c[0] == "audit-game")
            boot_call = next(c for c in calls if c[0] == "boot-game")
            self.assertEqual(audit_call[audit_call.index("--encoding") + 1], "gbk")
            self.assertEqual(boot_call[boot_call.index("--encoding") + 1], "gbk")
            self.assertEqual(boot_call[boot_call.index("--ticks") + 1], "450")
            self.assertEqual(boot_call[boot_call.index("--input-script") + 1], "10:confirm:2")
            dxa_vals = [boot_call[i + 1] for i, tok in enumerate(boot_call) if tok == "--dxa-key"]
            self.assertEqual(dxa_vals, ["key_cli", "key_m1", "key_m2"])

            summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
            self.assertEqual(summary["totals"]["logic_hazard_total_hits"], 2)
            self.assertEqual(summary["totals"]["unwaived_logic_hazard_total_hits"], 0)
            self.assertEqual(summary["totals"]["boot_invariant_violations_total"], 1)
            self.assertEqual(summary["totals"]["unwaived_boot_invariant_violations_total"], 0)

            # Explicit CLI --ticks overrides manifest ticks (CLI > manifest > default).
            argv_log.unlink(missing_ok=True)
            rc_ovr = cr.main(
                [
                    "--manifest",
                    str(manifest_path),
                    "--corpus-dir",
                    str(corpus),
                    "--filter",
                    "Alpha",
                    "--ticks",
                    "99",
                    "--encoding",
                    "utf8",
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                ]
            )
            self.assertEqual(rc_ovr, 0)
            calls2 = [json.loads(line) for line in argv_log.read_text(encoding="utf-8").splitlines()]
            self.assertEqual(calls2[0][calls2[0].index("--ticks") + 1], "99")
            self.assertEqual(calls2[0][calls2[0].index("--encoding") + 1], "utf8")

            # expected_map_id mismatch fails run!
            manifest["games"][0]["expected_map_id"] = 999
            manifest_path.write_text(json.dumps(manifest, indent=2), encoding="utf-8")
            rc_mismatch = cr.main(
                [
                    "--manifest",
                    str(manifest_path),
                    "--corpus-dir",
                    str(corpus),
                    "--filter",
                    "Alpha",
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                ]
            )
            self.assertEqual(rc_mismatch, 1)

    def test_run_stress_all_six_absolute_gates_and_phase2_browser_canaries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus"
            corpus.mkdir()
            (corpus / "CanaryGame.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            (corpus / "NativeOnly.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)

            phase_log = root / "phases.log"
            fake_cli = root / "fake_stress_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "sub = args[0]\n"
                "name = pathlib.Path(args[1]).name\n"
                f"with open({str(phase_log)!r}, 'a', encoding='utf-8') as fh:\n"
                "    fh.write(f'phase1:{sub}:{name}\\n')\n"
                "if sub == 'audit-game':\n"
                "    print(json.dumps({'failures': ['parse err 1']}))\n"
                "    sys.exit(1)\n"
                "elif sub == 'boot-game':\n"
                "    print(json.dumps({\n"
                "        'label': name, 'boot_ok': True, 'ticks_requested': 60, 'ticks_completed': 60,\n"
                "        'active_map_id': 1, 'dumped_frame': None,\n"
                "        'stuck_reports': [{'severity': 'stuck', 'render': {'black_screen': False}, 'recent_events': []}],\n"
                "        'invariants': {'camera_bounds_violations': [{'tick': 5, 'detail': 'oob'}]},\n"
                "        'perf_metrics': {'vfs_mount_ms': 1.0, 'font_load_ms': 0.2, 'db_parse_ms': 0.3, 'vm_tick_us': {'count': 60, 'mean_us': 50.0, 'p50_us': 45, 'p95_us': 80, 'p99_us': 90, 'max_us': 100}, 'frame_dump_render_ms': 0.0, 'resource_peaks': {'vfs_decoded_bytes': 8192, 'max_active_fibers': 1, 'max_picture_entries': 2, 'max_quad_count': 4, 'peak_rss_bytes': 20000000}}\n"
                "    }))\n"
                "elif sub == 'stress-game':\n"
                "    # Exit non-zero even while outputting valid JSON to verify check=False parsing.\n"
                "    print(json.dumps({\n"
                "        'label': name, 'boot_ok': True, 'ticks_requested': 60, 'ticks_completed': 60,\n"
                "        'error': None,\n"
                "        'stress': {\n"
                "            'cutscene_input_leaks': [{'tick': 2, 'detail': 'leak'}],\n"
                "            'depth_order_violations': [],\n"
                "            'solid_collision_violations': [{'tick': 4, 'detail': 'clip'}],\n"
                "            'unmasked_map_flashes': [],\n"
                "            'missing_asset_violations': [],\n"
                "            'raw_control_code_leaks': [],\n"
                "            'black_gameplay_frames': [],\n"
                "            'no_file_text_leaks': [],\n"
                "            'missing_inline_icons': [],\n"
                "            'overlapping_text_collisions': [],\n"
                "            'picture_flickers': [{'tick': 6, 'detail': 'flicker1'}, {'tick': 7, 'detail': 'flicker2'}]\n"
                "        },\n"
                "        'perf_metrics': {'vfs_mount_ms': 1.0, 'font_load_ms': 0.2, 'db_parse_ms': 0.3, 'vm_tick_us': {'count': 60, 'mean_us': 55.0, 'p50_us': 50, 'p95_us': 85, 'p99_us': 95, 'max_us': 110}, 'frame_dump_render_ms': 0.0, 'resource_peaks': {'vfs_decoded_bytes': 8192, 'max_active_fibers': 1, 'max_picture_entries': 2, 'max_quad_count': 4, 'peak_rss_bytes': 20000000}}\n"
                "    }))\n"
                "    sys.exit(1)\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)

            manifest_path = root / "manifest.json"
            manifest_path.write_text(
                json.dumps(
                    {
                        "schema_version": cm.MANIFEST_SCHEMA_VERSION,
                        "games": [
                            {
                                "game_id": "CanaryGame",
                                "path": "CanaryGame.zip",
                                "generation_bucket": "G4-WolfCrypt35",
                                "canary": True,
                                "browser_canary": True,
                                "encoding_override": "utf8",
                                "input_script": "5:confirm:2",
                            },
                            {
                                "game_id": "NativeOnly",
                                "path": "NativeOnly.zip",
                                "generation_bucket": "G1-Classic2x",
                                "canary": True,
                                "browser_canary": False,
                            },
                        ],
                    }
                ),
                encoding="utf-8",
            )

            # `--run-browser-canaries` without `--candidate` must exit 2.
            self.assertEqual(
                cr.main(
                    [
                        "--manifest",
                        str(manifest_path),
                        "--corpus-dir",
                        str(corpus),
                        "--wolf-cli",
                        str(fake_cli),
                        "--run-browser-canaries",
                    ]
                ),
                2,
            )

            cand_dir = root / "candidate"
            cand_dir.mkdir()
            out_dir = root / "out"

            browser_calls: list[list[str]] = []

            def fake_run_browser(entry, game_path, candidate_dir, args, reports_dir, **kwargs):
                with open(phase_log, "a", encoding="utf-8") as fh:
                    fh.write(f"phase2:browser:{game_path.name}\n")
                browser_calls.append([game_path.name, str(kwargs.get("input_script")), str(kwargs.get("encoding"))])
                entry["browser_metrics"] = cr.parse_browser_smoke_report(
                    {
                        "schemaVersion": "wolf-browser-smoke-report/v1",
                        "coldStartToFirstFrameMs": 312.5,
                        "loadProgress": {"totalBytes": 4096, "cacheHits": 1, "cacheMisses": 2},
                        "diagReport": {
                            "renderer": {
                                "backend": "WebGL2",
                                "deviceRecoveryCount": 0,
                                "textureCache": {"usedBytes": 65536, "evictionCount": 0},
                                "textureAtlas": {"activePages": 1, "utilization": 0.42},
                            },
                            "performance": {"fps": 60.0, "avgFrameMs": 4.2, "p95FrameMs": 6.1},
                            "audio": {"underrunCount": 0},
                            "video": {"activeStreams": 0, "residentBytes": 0, "peakResidentBytes": 2097152},
                            "compat": {"cosmetic": 0, "assetMissing": 0, "logicHazard": 0},
                        },
                    },
                    process_ok=True,
                )
                entry["browser_elapsed_secs"] = 0.5

            with mock.patch.object(cr, "run_browser_canary", side_effect=fake_run_browser):
                base_argv = [
                    "--manifest",
                    str(manifest_path),
                    "--corpus-dir",
                    str(corpus),
                    "--wolf-cli",
                    str(fake_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--ticks",
                    "60",
                    "--check-invariants",
                    "--run-audit",
                    "--run-stress",
                    "--run-browser-canaries",
                    "--candidate",
                    str(cand_dir),
                    "--jobs",
                    "2",
                ]
                self.assertEqual(cr.main(base_argv), 0)

                # Verify Phase 2 ran ONLY for browser_canary=True and STRICTLY AFTER all Phase 1 stages!
                events = phase_log.read_text(encoding="utf-8").splitlines()
                p2_indices = [i for i, e in enumerate(events) if e.startswith("phase2:")]
                p1_indices = [i for i, e in enumerate(events) if e.startswith("phase1:")]
                self.assertEqual(len(p2_indices), 1)
                self.assertGreater(min(p2_indices), max(p1_indices))
                self.assertEqual(browser_calls, [["CanaryGame.zip", "5:confirm:2", "utf8"]])

                summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
                t = summary["totals"]
                self.assertEqual(t["boot_invariant_violations_total"], 2)
                self.assertEqual(t["stress_hard_violations_total"], 4)  # 2 per game * 2 games
                self.assertEqual(t["stress_flickers_total"], 4)  # 2 per game * 2 games
                self.assertEqual(t["stuck_games_count"], 2)
                self.assertEqual(t["audit_failures_total"], 2)
                self.assertEqual(t["browser_canaries_ran"], 1)
                self.assertEqual(t["browser_canaries_ok_count"], 1)

                # Verify all 6 absolute CI gates trigger exit 1 when exceeded and pass at exact limit.
                for flag, failing_val, passing_val in [
                    ("--max-invariant-violations", "1", "2"),
                    ("--max-stress-violations", "3", "4"),
                    ("--max-stress-flickers", "3", "4"),
                    ("--max-stuck-games", "1", "2"),
                    ("--max-audit-failures", "1", "2"),
                ]:
                    self.assertEqual(cr.main([*base_argv, flag, failing_val]), 1, f"{flag} should fail")
                    self.assertEqual(cr.main([*base_argv, flag, passing_val]), 0, f"{flag} should pass")

            # Verify --max-timeouts gate triggers exit 1 when subprocess times out.
            slow_cli = root / "slow_cli.py"
            slow_cli.write_text(
                f"#!{sys.executable}\nimport time\ntime.sleep(5)\n",
                encoding="utf-8",
            )
            slow_cli.chmod(slow_cli.stat().st_mode | stat.S_IXUSR)
            rc_to = cr.main(
                [
                    "--corpus-dir",
                    str(corpus),
                    "--filter",
                    "CanaryGame",
                    "--wolf-cli",
                    str(slow_cli),
                    "--output-dir",
                    str(out_dir),
                    "--no-dump-frames",
                    "--timeout-secs",
                    "1",
                    "--max-timeouts",
                    "0",
                ]
            )
            self.assertEqual(rc_to, 1)

    def test_save_baseline_strict_privacy_allowlist_drops_all_sensitive_fields(self) -> None:
        games = [
            {
                "game_id": "g-abcdef123456",
                "label": "/home/secret_user/games/SecretTitle.zip",
                "path": "/home/secret_user/games/SecretTitle.zip",
                "generation_bucket": "G4-WolfCrypt35",
                "has_heavy_media": True,
                "inferred_encoding": "Utf8",
                "media_summary": {
                    "has_midi": True,
                    "ogv_count": 2,
                    "max_ogv_bytes": 5_000_000,
                    "wolfx_font_count": 1,
                    "prebundled_native_sav_count": 0,
                    "extra_secret_field": "SECRET_MEDIA_LEAK",
                },
                "boot_ok": True,
                "completed_cleanly": True,
                "audit_ok": False,
                "audit_failures": ["SECRET_AUDIT_STACK_TRACE /home/secret_user/Map001.mps"],
                "expected_map_id": 1,
                "active_map_id": 1,
                "stuck_reports_count": 0,
                "waived_logic_hazards": ["DB_250_OOB_READ"],
                "logic_hazards": {
                    "DB_250_OOB_READ": {"hits": 2, "sample": "SECRET_SAMPLE_DIAG_TEXT"},
                    "MISSING_COMMON_EVENT": {"hits": 1, "sample": "SECRET_CE_NAME"},
                    "not a valid code": {"hits": 99, "sample": "SECRET_BAD_CODE"},
                },
                "missing_assets": {
                    "MISSING_PICTURE_ASSET": {"hits": 3, "sample": "/home/secret_user/Pic.png"}
                },
                "boot_invariant_counts": {
                    "raw_control_code_leaks": 1,
                    "unrecognized_key": 42,
                },
                "stress_ok": True,
                "stress_hard_invariant_counts": {"cutscene_input_leaks": 0},
                "stress_flickers": 2,
                "frame_warnings": [
                    {
                        "warning_kind": "black_frame",
                        "detail": "SECRET_FRAME_DETAIL",
                        "frame_path": "/tmp/secret_frames/000.png",
                    },
                    {
                        "warning_kind": "render_warning",
                        "detail": "SECRET_RENDER_WARNING",
                        "frame_path": "/tmp/secret_frames/000.png",
                    },
                ],
                "perf_metrics": {
                    "vfs_mount_ms": 2.5,
                    "font_load_ms": 1.1,
                    "db_parse_ms": 3.2,
                    "vm_tick_us": {
                        "count": 300,
                        "mean_us": 90.0,
                        "p50_us": 85,
                        "p95_us": 120,
                        "p99_us": 140,
                        "max_us": 160,
                    },
                    "frame_dump_render_ms": 12.0,
                    "resource_peaks": {
                        "vfs_decoded_bytes": 100_000,
                        "max_active_fibers": 4,
                        "max_picture_entries": 10,
                        "max_quad_count": 40,
                        "peak_rss_bytes": 33_554_432,
                    },
                },
                "browser_metrics": {
                    "ok": True,
                    "cold_start_to_first_frame_ms": 400.0,
                    "backend": "WebGL2",
                    "audio_underrun_count": 0,
                    "video_peak_resident_bytes": 4_194_304,
                    "secret_url": "https://user:pass@example.com/SECRET_URL",
                },
                "boot_error": "SECRET_BOOT_TRACEBACK",
                "waivers_notes": "SECRET_WAIVER_NOTE",
            }
        ]
        baseline = cb.build_sanitized_baseline(
            games,
            {
                "ticks": 300,
                "mode": "compat",
                "corpus_dirs": ["/home/secret_user/games"],
                "font": "/usr/share/fonts/secret.ttf",
                "anonymized": True,
            },
        )
        serialized = json.dumps(baseline, ensure_ascii=False)

        self.assertEqual(baseline["schema_version"], cb.BASELINE_SCHEMA_VERSION)
        self.assertNotIn("corpus_dirs", baseline)
        self.assertNotIn("corpus_dirs", baseline["options"])
        for forbidden in (
            "/home/secret_user",
            "/tmp/secret_frames",
            "SecretTitle",
            "SECRET_SAMPLE_DIAG_TEXT",
            "SECRET_CE_NAME",
            "SECRET_BAD_CODE",
            "SECRET_AUDIT_STACK_TRACE",
            "SECRET_MEDIA_LEAK",
            "SECRET_FRAME_DETAIL",
            "SECRET_RENDER_WARNING",
            "SECRET_BOOT_TRACEBACK",
            "SECRET_WAIVER_NOTE",
            "SECRET_URL",
            "frame_path",
            "unrecognized_key",
        ):
            self.assertNotIn(forbidden, serialized, f"privacy leak detected: {forbidden}")

        rec = baseline["games"]["g-abcdef123456"]
        self.assertEqual(rec["audit_failures"], 1)
        self.assertEqual(rec["logic_hazard_counts"], {"DB_250_OOB_READ": 2, "MISSING_COMMON_EVENT": 1})
        self.assertEqual(rec["unwaived_logic_hazard_counts"], {"MISSING_COMMON_EVENT": 1})
        self.assertEqual(rec["blank_screen_warnings"], ["black_frame"])
        self.assertEqual(baseline["bucket_summary"]["G4-WolfCrypt35"]["games_total"], 1)
        self.assertEqual(baseline["bucket_summary"]["HeavyMedia"]["games_total"], 1)
        self.assertEqual(baseline["bucket_summary"]["G4-WolfCrypt35"]["median_p95_tick_us"], 120)

    def test_baseline_diff_compat_dual_thresholds_backend_waivers_and_canary_subset(self) -> None:
        def make_entry(
            game_id: str,
            *,
            p95_us: int = 100,
            vfs_bytes: int = 10_485_760,
            rss_bytes: int = 52_428_800,
            video_peak: int = 10_485_760,
            backend: str = "WebGL2",
            underruns: int = 0,
            boot_ok: bool = True,
            clean: bool = True,
            audit_failures: int = 0,
            stuck: int = 0,
            logic_hazards: dict[str, int] | None = None,
            boot_invs: dict[str, int] | None = None,
            stress_invs: dict[str, int] | None = None,
            blank: list[str] | None = None,
            expected_map_id: int | None = None,
            active_map_id: int | None = 1,
        ) -> dict[str, object]:
            return {
                "game_id": game_id,
                "label": f"{game_id}.zip",
                "generation_bucket": "G4-WolfCrypt35",
                "has_heavy_media": False,
                "inferred_encoding": "utf8",
                "boot_ok": boot_ok,
                "completed_cleanly": clean,
                "audit_ok": audit_failures == 0,
                "audit_failures": [f"err{i}" for i in range(audit_failures)],
                "expected_map_id": expected_map_id,
                "active_map_id": active_map_id,
                "stuck_reports_count": stuck,
                "logic_hazards": {k: {"hits": v, "sample": ""} for k, v in (logic_hazards or {}).items()},
                "boot_invariant_counts": boot_invs or {},
                "stress_ok": sum((stress_invs or {}).values()) == 0,
                "stress_hard_invariant_counts": stress_invs or {},
                "stress_flickers": 0,
                "frame_warnings": [{"warning_kind": w} for w in (blank or [])],
                "perf_metrics": {
                    "vfs_mount_ms": 1.0,
                    "font_load_ms": 0.5,
                    "db_parse_ms": 0.5,
                    "vm_tick_us": {"count": 100, "mean_us": float(p95_us), "p50_us": p95_us, "p95_us": p95_us, "p99_us": p95_us, "max_us": p95_us},
                    "frame_dump_render_ms": 0.0,
                    "resource_peaks": {
                        "vfs_decoded_bytes": vfs_bytes,
                        "max_active_fibers": 1,
                        "max_picture_entries": 1,
                        "max_quad_count": 1,
                        "peak_rss_bytes": rss_bytes,
                    },
                },
                "browser_metrics": {
                    "ok": True,
                    "cold_start_to_first_frame_ms": 200.0,
                    "backend": backend,
                    "audio_underrun_count": underruns,
                    "video_peak_resident_bytes": video_peak,
                },
            }

        saved = cb.build_sanitized_baseline(
            [
                make_entry("micro_noise", p95_us=10, vfs_bytes=4096, rss_bytes=4096, video_peak=4096, backend="Software2D"),
                make_entry("perf_spike", p95_us=200, vfs_bytes=10 * 1024 * 1024, rss_bytes=10 * 1024 * 1024, video_peak=10 * 1024 * 1024),
                make_entry("compat_reg", backend="WebGPU", expected_map_id=1, active_map_id=1),
                make_entry("waived_game"),
                make_entry("omitted_in_canary"),
            ],
            {"ticks": 100, "mode": "compat", "run_audit": True, "run_stress": True, "run_browser_canaries": True},
        )

        # Current canary run:
        # - `micro_noise`: 10us -> 15us (+50%, delta 5<=50) & 4KiB -> 6KiB (+50%, delta 2KiB<=1MiB) + backend UPGRADE Software2D->WebGL2 => ZERO regressions!
        # - `perf_spike`: 200us -> 320us (+60%, delta 120>50) & 10MiB -> 15MiB (+50%, delta 5MiB>1MiB) => 4 PERF_REGRESSION alerts!
        # - `compat_reg`: boot fail, expected_map mismatch, audit_failures 0->1, stuck 0->1, unwaived LH, boot inv, stress inv, blank screen, WebGPU->WebGL2 downgrade, underrun 0->2!
        # - `waived_game`: LH + boot inv + stress inv increased, ALL explicitly waived => ZERO compat regressions!
        # - `omitted_in_canary`: skipped cleanly!
        # - `brand_new_game`: recorded in new_games!
        current = cb.build_sanitized_baseline(
            [
                make_entry("micro_noise", p95_us=15, vfs_bytes=6144, rss_bytes=6144, video_peak=6144, backend="WebGL2"),
                make_entry("perf_spike", p95_us=320, vfs_bytes=15 * 1024 * 1024, rss_bytes=15 * 1024 * 1024, video_peak=15 * 1024 * 1024),
                make_entry(
                    "compat_reg",
                    boot_ok=False,
                    clean=False,
                    audit_failures=1,
                    stuck=1,
                    logic_hazards={"MISSING_COMMON_EVENT": 2},
                    boot_invs={"fatal_vm_aborts": 1},
                    stress_invs={"depth_order_violations": 1},
                    blank=["black_frame"],
                    backend="WebGL2",
                    underruns=2,
                    expected_map_id=1,
                    active_map_id=9,
                ),
                make_entry(
                    "waived_game",
                    logic_hazards={"DB_250_OOB_READ": 3},
                    boot_invs={"raw_control_code_leaks": 2},
                    stress_invs={"cutscene_input_leaks": 1},
                ),
                make_entry("brand_new_game"),
            ],
            {"ticks": 100, "mode": "compat", "run_audit": True, "run_stress": True, "run_browser_canaries": True},
        )

        diff = cb.diff_against_baseline(
            current,
            saved,
            waivers_by_game={
                "waived_game": {
                    "allowed_logic_hazards": ["DB_250_OOB_READ"],
                    "allowed_invariants": ["raw_control_code_leaks", "cutscene_input_leaks"],
                }
            },
        )
        self.assertEqual(diff["skipped_from_baseline"], ["omitted_in_canary"])
        self.assertEqual(diff["new_games"], ["brand_new_game"])
        self.assertEqual(diff["compared_games"], 4)

        # micro_noise and waived_game must have ZERO compat and ZERO perf regressions!
        self.assertEqual([r for r in diff["compat_regressions"] if r["game_id"] in {"micro_noise", "waived_game"}], [])
        self.assertEqual([r for r in diff["perf_regressions"] if r["game_id"] in {"micro_noise", "waived_game"}], [])

        # perf_spike must trigger all 4 dual-threshold PERF_REGRESSION alerts.
        perf_metrics_flagged = {r["metric"] for r in diff["perf_regressions"] if r["game_id"] == "perf_spike"}
        self.assertEqual(
            perf_metrics_flagged,
            {
                "vm_tick_us.p95_us",
                "resource_peaks.vfs_decoded_bytes",
                "resource_peaks.peak_rss_bytes",
                "browser.video.peakResidentBytes",
            },
        )

        # compat_reg must flag every single compat regression category.
        compat_kinds = {r["kind"] for r in diff["compat_regressions"] if r["game_id"] == "compat_reg"}
        self.assertEqual(
            compat_kinds,
            {
                "boot_regression",
                "clean_completion_regression",
                "expected_map_mismatch",
                "audit_regression",
                "stuck_regression",
                "logic_hazard_regression",
                "boot_invariant_regression",
                "stress_invariant_regression",
                "blank_screen_regression",
                "browser_backend_downgrade",
                "browser_audio_underrun_regression",
            },
        )

        # Verify Markdown diff renderer includes both tables cleanly.
        diff_md = "\n".join(cb.render_baseline_diff_markdown(diff))
        self.assertIn("PERF_REGRESSION", diff_md)
        self.assertIn("browser_backend_downgrade", diff_md)

        # Verify CLI exit code behavior: perf-only regression exits 0 by default, 1 with --fail-on-perf-regression.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus"
            corpus.mkdir()
            (corpus / "FastGame.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            base_json = root / "baseline.json"
            base_json.write_text(
                json.dumps(
                    cb.build_sanitized_baseline(
                        [make_entry("FastGame", p95_us=200, vfs_bytes=10 * 1024 * 1024, rss_bytes=10 * 1024 * 1024)],
                        {"ticks": 60, "mode": "compat"},
                    )
                ),
                encoding="utf-8",
            )
            fake_cli = root / "perf_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json\n"
                "print(json.dumps({\n"
                "    'label': 'FastGame.zip', 'boot_ok': True, 'ticks_requested': 60, 'ticks_completed': 60,\n"
                "    'active_map_id': 1, 'dumped_frame': None, 'invariants': {},\n"
                "    'perf_metrics': {'vfs_mount_ms': 1.0, 'font_load_ms': 0.5, 'db_parse_ms': 0.5,\n"
                "        'vm_tick_us': {'count': 60, 'mean_us': 320.0, 'p50_us': 300, 'p95_us': 320, 'p99_us': 330, 'max_us': 340},\n"
                "        'frame_dump_render_ms': 0.0,\n"
                "        'resource_peaks': {'vfs_decoded_bytes': 15728640, 'max_active_fibers': 1, 'max_picture_entries': 1, 'max_quad_count': 1, 'peak_rss_bytes': 10485760}}\n"
                "}))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)
            out_dir = root / "out"
            common_args = [
                "--corpus-dir",
                str(corpus),
                "--wolf-cli",
                str(fake_cli),
                "--output-dir",
                str(out_dir),
                "--no-dump-frames",
                "--ticks",
                "60",
                "--baseline",
                str(base_json),
            ]
            self.assertEqual(cr.main(common_args), 0)
            self.assertEqual(cr.main([*common_args, "--fail-on-perf-regression"]), 1)

    def test_parser_format_help_succeeds(self) -> None:
        help_text = cr.build_arg_parser().format_help()
        self.assertIn("--perf-regression-pct", help_text)
        self.assertIn("--mem-regression-pct", help_text)
        self.assertIn("--canary-per-bucket", help_text)
        self.assertIn("--browser-canary-per-bucket", help_text)
        self.assertIn("--canary-game", help_text)
        self.assertIn("--browser-canary-game", help_text)

    def test_issue_143_init_manifest_canary_selection_documented_workflow_and_clear_errors(self) -> None:
        import contextlib
        import io

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus"
            corpus.mkdir()
            for name in ("A_G1_First.zip", "B_G1_Second.zip", "C_G1_Heavy.zip", "D_G4_Modern.zip"):
                (corpus / name).write_bytes(b"PK\x05\x06" + b"\x00" * 18)

            fake_cli = root / "fake_cli.py"
            fake_cli.write_text(
                f"#!{sys.executable}\n"
                "import json, pathlib, sys\n"
                "args = sys.argv[1:]\n"
                "sub, name = args[0], pathlib.Path(args[1]).name\n"
                "if sub == 'inspect-game':\n"
                "    bucket = 'G4-WolfCrypt35' if 'G4' in name else 'G1-Classic2x'\n"
                "    heavy = 'Heavy' in name\n"
                "    print(json.dumps({\n"
                "        'label': name, 'effective_encoding': 'Utf8' if 'G4' in name else 'Cp932',\n"
                "        'fingerprint': {'generation_bucket': bucket, 'has_heavy_media': heavy, 'media_summary': {'has_midi': heavy, 'ogv_count': 0, 'max_ogv_bytes': 0, 'wolfx_font_count': 0, 'prebundled_native_sav_count': 0}}\n"
                "    }))\n"
                "elif sub == 'audit-game':\n"
                "    print(json.dumps({'failures': []}))\n"
                "elif sub == 'boot-game':\n"
                "    print(json.dumps({\n"
                "        'label': name, 'boot_ok': True, 'ticks_requested': 30, 'ticks_completed': 30,\n"
                "        'active_map_id': 1, 'dumped_frame': None, 'invariants': {},\n"
                "        'perf_metrics': {'vfs_mount_ms': 1.0, 'font_load_ms': 0.2, 'db_parse_ms': 0.2, 'vm_tick_us': {'count': 30, 'mean_us': 40.0, 'p50_us': 40, 'p95_us': 50, 'p99_us': 55, 'max_us': 60}, 'frame_dump_render_ms': 0.0, 'resource_peaks': {'vfs_decoded_bytes': 1024, 'max_active_fibers': 1, 'max_picture_entries': 1, 'max_quad_count': 2, 'peak_rss_bytes': 1000000}}\n"
                "    }))\n",
                encoding="utf-8",
            )
            fake_cli.chmod(fake_cli.stat().st_mode | stat.S_IXUSR)

            # 1. Default `--init-manifest` selects 1 canary per bucket + HeavyMedia coverage
            #    and 1 browser_canary per bucket, so documented Step 1 -> 2 -> 3 works out of box!
            manifest_default = root / "manifest-default.json"
            self.assertEqual(
                cr.main(
                    [
                        "--init-manifest",
                        str(manifest_default),
                        "--corpus-dir",
                        str(corpus),
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                ),
                0,
            )
            data = json.loads(manifest_default.read_text(encoding="utf-8"))
            by_path = {rec["path"]: rec for rec in data["games"]}
            self.assertTrue(by_path["A_G1_First.zip"]["canary"])
            self.assertTrue(by_path["A_G1_First.zip"]["browser_canary"])
            self.assertFalse(by_path["B_G1_Second.zip"]["canary"])
            self.assertFalse(by_path["B_G1_Second.zip"]["browser_canary"])
            self.assertTrue(by_path["C_G1_Heavy.zip"]["canary"])  # HeavyMedia cross-slice guarantee
            self.assertFalse(by_path["C_G1_Heavy.zip"]["browser_canary"])
            self.assertTrue(by_path["D_G4_Modern.zip"]["canary"])
            self.assertTrue(by_path["D_G4_Modern.zip"]["browser_canary"])

            # Documented Step 2 (full baseline) + Step 3 (`--tier canary --baseline`) pass with exit 0!
            baseline_path = root / "baseline.json"
            self.assertEqual(
                cr.main(
                    [
                        "--manifest",
                        str(manifest_default),
                        "--corpus-dir",
                        str(corpus),
                        "--output-dir",
                        str(root / "full-run"),
                        "--no-dump-frames",
                        "--ticks",
                        "30",
                        "--wolf-cli",
                        str(fake_cli),
                        "--save-baseline",
                        str(baseline_path),
                    ]
                ),
                0,
            )
            self.assertEqual(
                cr.main(
                    [
                        "--manifest",
                        str(manifest_default),
                        "--corpus-dir",
                        str(corpus),
                        "--tier",
                        "canary",
                        "--output-dir",
                        str(root / "canary-run"),
                        "--no-dump-frames",
                        "--ticks",
                        "30",
                        "--wolf-cli",
                        str(fake_cli),
                        "--baseline",
                        str(baseline_path),
                        "--fail-on-perf-regression",
                    ]
                ),
                0,
            )
            canary_summary = json.loads(
                (root / "canary-run" / "summary.json").read_text(encoding="utf-8")
            )
            self.assertEqual(len(canary_summary["games"]), 3)

            # 2. `--canary-per-bucket 0` leaves all flags false; `--tier canary` exits 2 with a
            #    clear, non-misleading error (NOT "no WOLF games ... discovered").
            manifest_none = root / "manifest-none.json"
            self.assertEqual(
                cr.main(
                    [
                        "--init-manifest",
                        str(manifest_none),
                        "--corpus-dir",
                        str(corpus),
                        "--canary-per-bucket",
                        "0",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                ),
                0,
            )
            none_data = json.loads(manifest_none.read_text(encoding="utf-8"))
            self.assertTrue(all(not r["canary"] and not r["browser_canary"] for r in none_data["games"]))

            stderr_buf = io.StringIO()
            with contextlib.redirect_stderr(stderr_buf):
                rc_empty_canary = cr.main(
                    [
                        "--manifest",
                        str(manifest_none),
                        "--corpus-dir",
                        str(corpus),
                        "--tier",
                        "canary",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                )
            self.assertEqual(rc_empty_canary, 2)
            err_msg = stderr_buf.getvalue()
            self.assertIn("4 games", err_msg)
            self.assertIn("--tier canary", err_msg)
            self.assertNotIn("no WOLF games (.zip or game directories) discovered", err_msg)

            # 3. Bucket zero-match on non-empty manifest also emits accurate filter error.
            stderr_bucket = io.StringIO()
            with contextlib.redirect_stderr(stderr_bucket):
                rc_empty_bucket = cr.main(
                    [
                        "--manifest",
                        str(manifest_default),
                        "--corpus-dir",
                        str(corpus),
                        "--bucket",
                        "G5-ProChaCha",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                )
            self.assertEqual(rc_empty_bucket, 2)
            self.assertIn("--bucket G5-ProChaCha", stderr_bucket.getvalue())
            self.assertNotIn("no WOLF games (.zip or game directories) discovered", stderr_bucket.getvalue())

            # 4. Explicit `--canary-game` / `--browser-canary-game` disables auto-selection unless overridden.
            manifest_explicit = root / "manifest-explicit.json"
            self.assertEqual(
                cr.main(
                    [
                        "--init-manifest",
                        str(manifest_explicit),
                        "--corpus-dir",
                        str(corpus),
                        "--canary-game",
                        "B_G1_Second",
                        "--browser-canary-game",
                        "D_G4_Modern",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                ),
                0,
            )
            exp_by_path = {
                rec["path"]: rec
                for rec in json.loads(manifest_explicit.read_text(encoding="utf-8"))["games"]
            }
            self.assertFalse(exp_by_path["A_G1_First.zip"]["canary"])
            self.assertTrue(exp_by_path["B_G1_Second.zip"]["canary"])
            self.assertFalse(exp_by_path["B_G1_Second.zip"]["browser_canary"])
            self.assertFalse(exp_by_path["D_G4_Modern.zip"]["canary"])
            self.assertTrue(exp_by_path["D_G4_Modern.zip"]["browser_canary"])

            # 5. Negative counts and init-only flags without `--init-manifest` fail with exit 2.
            self.assertEqual(
                cr.main(
                    [
                        "--init-manifest",
                        str(root / "bad.json"),
                        "--corpus-dir",
                        str(corpus),
                        "--canary-per-bucket",
                        "-1",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                ),
                2,
            )
            self.assertEqual(
                cr.main(
                    [
                        "--manifest",
                        str(manifest_default),
                        "--canary-per-bucket",
                        "1",
                        "--wolf-cli",
                        str(fake_cli),
                    ]
                ),
                2,
            )


if __name__ == "__main__":
    unittest.main()
