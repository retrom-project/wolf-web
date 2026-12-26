#!/usr/bin/env python3
"""Unit tests for the generic single-level ESM helper inliner in build_retrom_candidate.py."""
from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

SCRIPTS_DIR = Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from build_retrom_candidate import (  # noqa: E402
    assert_no_forbidden_bundle_imports,
    find_esm_helper_imports,
    inline_esm_helpers,
)


class BuildRetromCandidateInlinerTests(unittest.TestCase):
    def test_help_flag_exits_zero(self) -> None:
        proc = subprocess.run(
            [sys.executable, "-B", str(SCRIPTS_DIR / "build_retrom_candidate.py"), "--help"],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("Usage: build_retrom_candidate.py", proc.stdout)

    def test_multiline_quotes_trailing_comma_aliases_and_host_dir(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wolf-inliner-test-") as td:
            base = Path(td)
            (base / "worker").mkdir()
            (base / "host").mkdir()
            (base / "worker/example.mjs").write_text(
                "// import('./comment-ignored.mjs')\n"
                "export const a = 40;\n"
                "export function b(x) { return x + 2; }\n"
                "export async function runAsync() { return a; }\n"
                "export class Box { constructor(v) { this.v = v; } }\n",
                encoding="utf-8",
            )
            (base / "host/util.mjs").write_text(
                "export const label = 'ok';\n"
                "export function fmt(v) { return `${label}:${v}`; }\n",
                encoding="utf-8",
            )
            entry = (
                "import {\n"
                "  a,\n"
                "  b as c,\n"
                "  b as cDup,\n"
                "  Box as Wrapper,\n"
                "} from \"./worker/example.mjs\";\n"
                "import { fmt as formatValue, } from './host/util.mjs'\n"
                "const result = formatValue(new Wrapper(c(a)).v + cDup(0));\n"
            )
            self.assertEqual(
                find_esm_helper_imports(entry),
                ["./worker/example.mjs", "./host/util.mjs"],
            )
            inlined, paths = inline_esm_helpers(
                entry,
                base_dir=base,
                allowed_prefixes=("./worker/", "./host/"),
                entry_label="entry.mjs",
                allow_annotated_runtime_import=False,
                check_syntax=False,
            )
            self.assertEqual(paths, ["./worker/example.mjs", "./host/util.mjs"])
            self.assertIn("const {a, b: c, b: cDup, Box: Wrapper} = (() => {", inlined)
            self.assertIn("  return {a, b, Box};", inlined)
            self.assertIn("const {fmt: formatValue} = (() => {", inlined)
            self.assertIn("  return {fmt};", inlined)
            assert_no_forbidden_bundle_imports(
                inlined,
                "entry.mjs",
                allow_exports=False,
                allow_annotated_runtime_import=False,
            )

    def test_rejects_nested_static_imports_in_helper(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wolf-inliner-nested-") as td:
            base = Path(td)
            (base / "worker").mkdir()
            (base / "worker/leaf.mjs").write_text("export const x = 1;\n", encoding="utf-8")
            (base / "worker/bad.mjs").write_text(
                'import {x} from "./leaf.mjs";\nexport const y = x + 1;\n',
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_NESTED_HELPER_IMPORT"):
                inline_esm_helpers(
                    'import {y} from "./worker/bad.mjs";\n',
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf-worker.mjs",
                    check_syntax=False,
                )

    def test_rejects_dynamic_imports_including_template_expressions_and_allows_vite_ignore_var(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wolf-inliner-dyn-") as td:
            base = Path(td)
            (base / "worker").mkdir()
            for idx, body in enumerate(
                [
                    'export async function f() { return import("./other.mjs"); }\n',
                    'export async function f(u) { return import(u); }\n',
                    'export async function f() { return import(/* @vite-ignore */ "./other.mjs"); }\n',
                    'export async function f() { return `${await import("./other.mjs")}`; }\n',
                ]
            ):
                path = base / f"worker/dyn{idx}.mjs"
                path.write_text(body, encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_DYNAMIC_IMPORT_FORBIDDEN"):
                    inline_esm_helpers(
                        f'import {{f}} from "./worker/dyn{idx}.mjs";\n',
                        base_dir=base,
                        allowed_prefixes=("./worker/",),
                        entry_label="wolf-worker.mjs",
                        allow_annotated_runtime_import=True,
                        check_syntax=False,
                    )

            # Annotated runtime URL expression is permitted ONLY when allow_annotated_runtime_import=True.
            runtime_path = base / "worker/runtime.mjs"
            runtime_path.write_text(
                "export async function load(msg) {\n"
                "  return import(/* @vite-ignore */ msg.syncClientURL);\n"
                "}\n",
                encoding="utf-8",
            )
            inlined, _ = inline_esm_helpers(
                'import {load} from "./worker/runtime.mjs";\n',
                base_dir=base,
                allowed_prefixes=("./worker/",),
                entry_label="wolf-worker.mjs",
                allow_annotated_runtime_import=True,
                check_syntax=False,
            )
            assert_no_forbidden_bundle_imports(
                inlined,
                "wolf-worker.mjs",
                allow_exports=False,
                allow_annotated_runtime_import=True,
            )
            with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_DYNAMIC_IMPORT_FORBIDDEN"):
                inline_esm_helpers(
                    'import {load} from "./worker/runtime.mjs";\n',
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf.mjs",
                    allow_annotated_runtime_import=False,
                    check_syntax=False,
                )

    def test_rejects_unsupported_exports_missing_exports_and_residual_entry_imports(self) -> None:
        with tempfile.TemporaryDirectory(prefix="wolf-inliner-exports-") as td:
            base = Path(td)
            (base / "worker").mkdir()

            (base / "worker/def.mjs").write_text("export default function f() {}\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_UNSUPPORTED_HELPER_EXPORT"):
                inline_esm_helpers(
                    'import {f} from "./worker/def.mjs";\n',
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf-worker.mjs",
                    check_syntax=False,
                )

            (base / "worker/reexp.mjs").write_text(
                "const a = 1;\nexport {a};\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_UNSUPPORTED_HELPER_EXPORT"):
                inline_esm_helpers(
                    'import {a} from "./worker/reexp.mjs";\n',
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf-worker.mjs",
                    check_syntax=False,
                )

            (base / "worker/ok.mjs").write_text("export const present = 1;\n", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_MISSING_HELPER_EXPORT"):
                inline_esm_helpers(
                    'import {absent} from "./worker/ok.mjs";\n',
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf-worker.mjs",
                    check_syntax=False,
                )

            # Unsupported `import * as` and default imports in entry file remain un-inlined and fail gate.
            for bad_entry in (
                'import {present} from "./worker/ok.mjs";\nimport * as ns from "./worker/ok.mjs";\n',
                'import {present} from "./worker/ok.mjs";\nimport def from "./worker/ok.mjs";\n',
                'import {present} from "./worker/ok.mjs";\nimport "./worker/ok.mjs";\n',
            ):
                inlined, _ = inline_esm_helpers(
                    bad_entry,
                    base_dir=base,
                    allowed_prefixes=("./worker/",),
                    entry_label="wolf-worker.mjs",
                    check_syntax=False,
                )
                with self.assertRaisesRegex(ValueError, "WOLF_BUNDLE_RESIDUAL_IMPORT"):
                    assert_no_forbidden_bundle_imports(
                        inlined,
                        "wolf-worker.mjs",
                        allow_exports=False,
                        allow_annotated_runtime_import=False,
                    )

            # Object property `export: () => ...` and `import.meta.url` must not false-trigger.
            assert_no_forbidden_bundle_imports(
                "const u = new URL('./a.wasm', import.meta.url);\nconst api = { export: () => u };\n",
                "wolf.mjs",
                allow_exports=False,
                allow_annotated_runtime_import=False,
            )


if __name__ == "__main__":
    unittest.main()
