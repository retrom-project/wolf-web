#!/usr/bin/env python3
"""Unit tests for `scripts/corpus_regression.py` (pure Python stdlib)."""

from __future__ import annotations

import argparse
from pathlib import Path
import struct
import tempfile
import unittest
import zlib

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
                "diagnostic_counts": {
                    "[MISSING_COMMON_EVENT] op=210 missing CE 99": 3,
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
            # must not double-count; total stays max(3, 2) == 3 while stuck_logic_hazard_events == 2.
            self.assertEqual(summary["totals"]["logic_hazard_total_hits"], 3)
            self.assertEqual(entry["stuck_logic_hazard_events"], 2)
            self.assertEqual(summary["totals"]["unsupported_total_hits"], 7)  # 5 + 2
            self.assertEqual(summary["totals"]["white_frame_games_count"], 1)
            self.assertEqual(summary["totals"]["black_frame_games_count"], 0)
            self.assertIn("MISSING_COMMON_EVENT", md)
            self.assertIn("UNSUPPORTED_ROUTE_OPCODE", md)
            self.assertIn("white_frame", md)

    def test_discover_games_finds_zips_and_unpacked_dirs_without_duplicates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Alpha.zip").write_bytes(b"PK\x05\x06" + b"\x00" * 18)
            unpacked = root / "BetaGame"
            (unpacked / "Data" / "BasicData").mkdir(parents=True)
            (unpacked / "Data" / "BasicData" / "Game.dat").write_bytes(b"stub")
            (root / "NotAGame").mkdir()

            found = cr.discover_games([root, root])
            self.assertEqual([p.name for p in found], ["Alpha.zip", "BetaGame"])


if __name__ == "__main__":
    unittest.main()
