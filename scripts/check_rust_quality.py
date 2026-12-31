#!/usr/bin/env python3
"""Structural Rust code-quality gate for the wolf-web workspace.

Enforces repository-wide invariants that rustfmt and clippy do not cover:
1. Strict unit-test separation: no inline `#[cfg(test)] mod ... { ... }` in production files.
2. Hard line-count ceilings for production (<= 1,000) and test (<= 1,500) Rust files.
3. Lint suppression hygiene: no unsafe_code allows outside wolf-ogv WASM ABI, and no
   blanket or complexity/safety clippy bypasses in production code.
4. Every workspace crate inherits `[lints] workspace = true`.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES_DIR = ROOT / "crates"

MAX_PROD_LINES = 1000
MAX_TEST_LINES = 1500

ALLOWED_UNSAFE_FILES = {
    "crates/wolf-ogv/src/wasm_exports.rs",
}

INLINE_TEST_MOD_RE = re.compile(r"^\s*#\[cfg\(test\)\]")
MOD_BLOCK_RE = re.compile(r"\bmod\s+[A-Za-z_][A-Za-z0-9_]*\s*\{")
ALLOW_ATTR_RE = re.compile(r"#!?\s*\[\s*allow\s*\(([^)]+)\)\s*\]")
UNSAFE_BLOCK_OR_FN_RE = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b)")
LINE_COMMENT_RE = re.compile(r"//[^\n]*")
BLOCK_COMMENT_RE = re.compile(r"/\*.*?\*/", re.DOTALL)

FORBIDDEN_PROD_ALLOWS = {
    "warnings",
    "clippy::all",
    "clippy::pedantic",
    "clippy::too_many_lines",
    "clippy::cognitive_complexity",
    "clippy::too_many_arguments",
    "clippy::unwrap_used",
    "clippy::expect_used",
}


def is_test_file(rel: str) -> bool:
    parts = rel.split("/")
    # crates/<crate>/tests/...
    if len(parts) >= 3 and parts[2] == "tests":
        return True
    # crates/<crate>/src/.../tests/... or .../tests.rs or ..._tests.rs or test_fixtures.rs
    name = parts[-1]
    if name in ("tests.rs", "test_fixtures.rs") or name.endswith("_tests.rs"):
        return True
    if "tests" in parts[3:]:
        return True
    return False


def check_file(path: Path, rel: str) -> list[str]:
    violations: list[str] = []
    text = path.read_text(encoding="utf-8")
    lines = text.splitlines()
    line_count = len(lines)
    test_file = is_test_file(rel)

    limit = MAX_TEST_LINES if test_file else MAX_PROD_LINES
    kind = "test" if test_file else "production"
    if line_count > limit:
        violations.append(
            f"{rel}: {kind} file has {line_count} lines (limit {limit})"
        )

    if not test_file:
        # 1. Check inline `#[cfg(test)] mod <name> {` blocks
        for idx, line in enumerate(lines):
            if INLINE_TEST_MOD_RE.match(line):
                window = "\n".join(lines[idx : idx + 6])
                if MOD_BLOCK_RE.search(window):
                    violations.append(
                        f"{rel}:{idx + 1}: inline `#[cfg(test)] mod ... {{ ... }}` block; "
                        "extract unit tests to a sibling `tests.rs` or `tests/` module"
                    )

        # 2. Check forbidden #[allow(...)] suppressions in production code
        for match in ALLOW_ATTR_RE.finditer(text):
            line_no = text.count("\n", 0, match.start()) + 1
            tokens = [t.strip() for t in match.group(1).split(",") if t.strip()]
            for tok in tokens:
                if tok == "unsafe_code" and rel not in ALLOWED_UNSAFE_FILES:
                    violations.append(
                        f"{rel}:{line_no}: `allow(unsafe_code)` is only permitted in "
                        f"{sorted(ALLOWED_UNSAFE_FILES)}"
                    )
                elif tok in FORBIDDEN_PROD_ALLOWS:
                    violations.append(
                        f"{rel}:{line_no}: forbidden production lint bypass `allow({tok})`"
                    )

        # 3. Forbid `unsafe {`, `unsafe fn`, `unsafe impl`, and `unsafe trait` (including
        #    multiline forms) even in files allowed to use `#[unsafe(no_mangle)]`
        if rel in ALLOWED_UNSAFE_FILES:
            stripped = BLOCK_COMMENT_RE.sub(
                lambda m: "\n" * m.group(0).count("\n"), text
            )
            stripped = LINE_COMMENT_RE.sub("", stripped)
            for match in UNSAFE_BLOCK_OR_FN_RE.finditer(stripped):
                line_no = stripped.count("\n", 0, match.start()) + 1
                violations.append(
                    f"{rel}:{line_no}: `unsafe` blocks/fns/impls/traits are forbidden in "
                    f"`{rel}` (only `#[unsafe(no_mangle)]` export attributes are allowed)"
                )

    return violations


def check_workspace_lints(crate_filter: str | None) -> list[str]:
    violations: list[str] = []
    for cargo_toml in sorted(CRATES_DIR.glob("*/Cargo.toml")):
        crate_name = cargo_toml.parent.name
        if crate_filter and crate_name != crate_filter:
            continue
        text = cargo_toml.read_text(encoding="utf-8")
        if not re.search(r"^\s*\[lints\]\s*\n\s*workspace\s*=\s*true\b", text, re.MULTILINE):
            rel = cargo_toml.relative_to(ROOT).as_posix()
            violations.append(f"{rel}: missing `[lints]\\nworkspace = true`")
    return violations


WASM_SESSION_IMPL_RE = re.compile(r"\bimpl\s+WolfWebSession\s*\{")
WASM_SESSION_FN_RE = re.compile(r"\bpub\s+(?:async\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(")
JS_SESSION_CALL_RE = re.compile(r"\b(?:session|activeSession)\??\.([a-z_][a-z0-9_]*)\b")


def strip_comments(text: str) -> str:
    stripped = BLOCK_COMMENT_RE.sub(lambda m: "\n" * m.group(0).count("\n"), text)
    return LINE_COMMENT_RE.sub("", stripped)


def extract_impl_blocks(text: str, header_re: re.Pattern[str]) -> list[str]:
    blocks: list[str] = []
    n = len(text)
    for match in header_re.finditer(text):
        i = match.end()
        depth = 1
        buf: list[str] = []
        while i < n and depth > 0:
            ch = text[i]
            # Raw string literal: r"..." / r#"..."# / br#"..."# (preceded by non-ident char)
            if ch in ("r", "b") and (i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")):
                j = i + 1
                if ch == "b" and j < n and text[j] == "r":
                    j += 1
                if ch == "r" or (j > i + 1):
                    hashes = 0
                    while j < n and text[j] == "#":
                        hashes += 1
                        j += 1
                    if j < n and text[j] == '"':
                        end_delim = '"' + "#" * hashes
                        end_idx = text.find(end_delim, j + 1)
                        i = n if end_idx == -1 else end_idx + len(end_delim)
                        buf.append(" ")
                        continue
            # Regular string literal "..."
            if ch == '"':
                i += 1
                while i < n:
                    if text[i] == "\\":
                        i += 2
                        continue
                    if text[i] == '"':
                        i += 1
                        break
                    i += 1
                buf.append(" ")
                continue
            # Char literal ('a', '\'', '{', '}') vs lifetime ('a, 'static)
            if ch == "'" and i + 2 < n:
                if text[i + 1] == "\\" and i + 3 < n:
                    end_q = text.find("'", i + 2)
                    if end_q != -1 and end_q - i <= 8:
                        i = end_q + 1
                        buf.append(" ")
                        continue
                elif text[i + 2] == "'":
                    i += 3
                    buf.append(" ")
                    continue
            if ch == "{":
                depth += 1
                buf.append(ch)
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    blocks.append("".join(buf))
                    break
                buf.append(ch)
            else:
                buf.append(ch)
            i += 1
    return blocks


def check_wasm_session_abi(crate_filter: str | None) -> list[str]:
    if crate_filter is not None and crate_filter != "wolf-web":
        return []
    wasm_api_path = CRATES_DIR / "wolf-web" / "src" / "wasm_api.rs"
    worker_entry = ROOT / "platform" / "web" / "wolf-worker.mjs"
    worker_dir = ROOT / "platform" / "web" / "worker"
    if not wasm_api_path.is_file() or not worker_entry.is_file():
        return []

    wasm_api_text = strip_comments(wasm_api_path.read_text(encoding="utf-8"))
    impl_blocks = extract_impl_blocks(wasm_api_text, WASM_SESSION_IMPL_RE)
    if not impl_blocks:
        return ["crates/wolf-web/src/wasm_api.rs: missing `impl WolfWebSession` block"]
    exported: set[str] = {"free"}  # wasm-bindgen auto-generated destructor
    for block in impl_blocks:
        exported.update(WASM_SESSION_FN_RE.findall(block))

    js_files = [worker_entry]
    if worker_dir.is_dir():
        js_files.extend(sorted(worker_dir.rglob("*.mjs")))

    violations: list[str] = []
    for js_path in js_files:
        rel = js_path.relative_to(ROOT).as_posix()
        js_text = strip_comments(js_path.read_text(encoding="utf-8"))
        for match in JS_SESSION_CALL_RE.finditer(js_text):
            method = match.group(1)
            if method not in exported:
                line_no = js_text.count("\n", 0, match.start()) + 1
                violations.append(
                    f"{rel}:{line_no}: JS worker references `WolfWebSession.{method}` "
                    "which is not exported by `crates/wolf-web/src/wasm_api.rs`"
                )
    return violations


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--crate",
        dest="crate_name",
        default=None,
        help="Check only a single crate under crates/<name>",
    )
    parser.add_argument(
        "--summary",
        action="store_true",
        help="Print summary statistics even when checks pass",
    )
    args = parser.parse_args()

    violations: list[str] = []
    violations.extend(check_workspace_lints(args.crate_name))
    violations.extend(check_wasm_session_abi(args.crate_name))

    prod_files = 0
    test_files = 0
    max_prod = (0, "")
    max_test = (0, "")

    search_root = CRATES_DIR / args.crate_name if args.crate_name else CRATES_DIR
    if not search_root.is_dir():
        print(f"error: crate directory not found: {search_root}", file=sys.stderr)
        return 2

    for path in sorted(search_root.rglob("*.rs")):
        rel = path.relative_to(ROOT).as_posix()
        n = len(path.read_text(encoding="utf-8").splitlines())
        if is_test_file(rel):
            test_files += 1
            if n > max_test[0]:
                max_test = (n, rel)
        else:
            prod_files += 1
            if n > max_prod[0]:
                max_prod = (n, rel)
        violations.extend(check_file(path, rel))

    if args.summary or violations:
        print(
            f"rust-quality: checked {prod_files} production files (max {max_prod[0]} lines: {max_prod[1]}) "
            f"and {test_files} test files (max {max_test[0]} lines: {max_test[1]})"
        )

    if violations:
        print(f"rust-quality: {len(violations)} violation(s):", file=sys.stderr)
        for v in violations:
            print(f"  - {v}", file=sys.stderr)
        return 1

    print(
        f"rust-quality: ok ({prod_files} production files <= {MAX_PROD_LINES} lines, "
        f"{test_files} test files <= {MAX_TEST_LINES} lines, zero inline test blocks, zero forbidden allows)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
