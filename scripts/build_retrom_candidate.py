#!/usr/bin/env python3
"""Build the reproducible wolf-web candidate distribution (`wolf-host-v1`, sourceKind=original)."""
from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import re
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True

import tempfile
import urllib.request
from pathlib import Path

from retrom_licenses import (
    FONT_COMMIT,
    FONT_LICENSE_SHA256,
    FONT_SHA256,
    ROOT,
    SOUNDFONT_COMMIT,
    SOUNDFONT_LICENSE_SHA256,
    SOUNDFONT_SHA256,
    dependency_graph,
    write_notices,
)

REPOSITORY = "https://github.com/retrom-project/wolf-web"
CORE_ID = "wolf_web"
ADAPTER_ABI = "wolf-host-v1"
WASM_BINDGEN_VERSION = "0.2.130"
BROWSER_FILES = (
    "audio-worklet.mjs",
    "font.ttf",
    "soundfont.sf2",
    "wolf-ogv.wasm",
    "wolf-worker.mjs",
    "wolf.mjs",
    "wolf_bg.wasm",
)
SUPPORT_FILES = (
    "FONT-OFL.txt",
    "LICENSE",
    "SOUNDFONT-GPL-2.0.txt",
    "THIRD-PARTY-NOTICES.md",
    "wolf-source.tar.gz",
)
CANDIDATE_ASSETS = ("wolf-web-LICENSE.txt", "wolf-web.tar.gz")
JS_BANNER = "/*! wolf-web: MPL-2.0; see LICENSE, THIRD-PARTY-NOTICES.md, and wolf-source.tar.gz. */\n"


def run(*args: str, env: dict[str, str] | None = None) -> None:
    subprocess.run(args, cwd=ROOT, env=env, check=True)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def digest(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def git(*args: str) -> str:
    if not (ROOT / ".git").exists():
        identity = json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))
        dirty = identity["dirty"] or source_rows() != identity["rows"]
        mapping = {
            ("branch", "--show-current"): identity["branch"],
            ("rev-parse", "HEAD"): identity["commit"],
            ("status", "--porcelain"): "modified source snapshot" if dirty else "",
        }
        return mapping[args]
    return subprocess.check_output(["git", *args], cwd=ROOT).decode("utf-8").strip()


def sources() -> list[str]:
    if not (ROOT / ".git").exists():
        return json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))["files"]
    raw = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
        cwd=ROOT,
    ).decode("utf-8")
    filtered = {
        name
        for name in raw.split("\0")
        if name and "/__pycache__/" not in f"/{name}" and not name.endswith(".pyc")
    }
    return sorted(filtered, key=lambda s: s.encode("utf-8"))


def source_rows() -> list[dict]:
    if not (ROOT / ".git").exists():
        rows = {
            r["path"]: r
            for r in json.loads((ROOT / ".retrom-source.json").read_text(encoding="utf-8"))["rows"]
        }
    else:
        rows = {}
    for name in sources():
        path = ROOT / name
        if path.is_file() and not path.is_symlink():
            rows[name] = {
                "mode": "100755" if path.stat().st_mode & 0o111 else "100644",
                "path": name,
                "sha256": digest(path),
            }
        else:
            rows.pop(name, None)
    return [rows[name] for name in sorted(rows, key=lambda s: s.encode("utf-8"))]


def source_identity() -> dict:
    branch = git("branch", "--show-current") or os.environ.get("RETROM_BUILD_BRANCH", "").strip()
    if not branch:
        raise ValueError("WOLF_DETACHED_BRANCH_REQUIRED")
    rows = source_rows()
    payload = json.dumps(rows, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return {
        "branch": branch,
        "commit": git("rev-parse", "HEAD"),
        "dirty": bool(git("status", "--porcelain")),
        "rows": rows,
        "sourceTreeSha256": sha256_bytes(payload),
    }


def _split_tar_path(path: str) -> tuple[str, str]:
    raw = path.encode("utf-8")
    if len(raw) <= 100:
        return path, ""
    idx = path.rfind("/")
    while idx > 0:
        prefix = path[:idx]
        name = path[idx + 1 :]
        if len(prefix.encode("utf-8")) <= 155 and len(name.encode("utf-8")) <= 100:
            return name, prefix
        idx = path.rfind("/", 0, idx)
    raise ValueError(f"WOLF_TAR_PATH_TOO_LONG: {path}")


def _ustar_header(path: str, size: int) -> bytes:
    """Emit the exact 512-byte deterministic ustar header validated by retrom-runtime's provider-bundle.mjs."""
    header = bytearray(512)
    name, prefix = _split_tar_path(path)
    name_b = name.encode("utf-8")
    prefix_b = prefix.encode("utf-8")
    if len(name_b) > 100 or len(prefix_b) > 155:
        raise ValueError(f"WOLF_TAR_PATH_TOO_LONG: {path}")
    header[0 : len(name_b)] = name_b
    header[100:108] = f"{0o644:07o}\0".encode("ascii")
    header[108:116] = b"0000000\0"
    header[116:124] = b"0000000\0"
    header[124:136] = f"{size:011o}\0".encode("ascii")
    header[136:148] = b"00000000000\0"
    header[148:156] = b"        "
    header[156] = ord("0")
    header[257:263] = b"ustar\0"
    header[263:265] = b"00"
    header[345 : 345 + len(prefix_b)] = prefix_b
    checksum = sum(header)
    header[148:156] = f"{checksum:06o}\0 ".encode("ascii")
    return bytes(header)


def write_deterministic_tar_gz(output: Path, entries: dict[str, bytes]) -> None:
    """Write a byte-identical ustar + gzip archive matching retrom-runtime's readDeterministicTarGz."""
    tar_buf = io.BytesIO()
    for path in sorted(entries.keys(), key=lambda s: s.encode("utf-8")):
        data = entries[path]
        tar_buf.write(_ustar_header(path, len(data)))
        tar_buf.write(data)
        rem = len(data) % 512
        if rem:
            tar_buf.write(b"\0" * (512 - rem))
    tar_buf.write(b"\0" * 1024)

    gz_buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=gz_buf, compresslevel=9, mtime=0) as gz:
        gz.write(tar_buf.getvalue())
    gz_bytes = bytearray(gz_buf.getvalue())
    gz_bytes[4:8] = b"\0\0\0\0"
    gz_bytes[9] = 255
    output.write_bytes(gz_bytes)


def _find_cached_asset(filenames: tuple[str, ...], expected_sha: str) -> Path | None:
    cache_env = os.environ.get("WOLF_FONT_CACHE_DIR")
    search_dirs: list[Path] = []
    if cache_env:
        search_dirs.append(Path(cache_env))
    for parent in ROOT.parents:
        for rel in (
            "project/retrom-core/ethornell-rs/dist/retrom-inputs/font",
            "project/retrom-core/cmvs-rs/dist/retrom-inputs/font",
            "project/retrom-core/yuris-kernel/dist/retrom-inputs/font",
            "project/retrom-core/siglus_rs/dist/retrom-inputs/font",
        ):
            d = parent / rel
            if d.is_dir():
                search_dirs.append(d)
        chunks_dir = parent / ".cache/runtime-providers/chunks"
        if chunks_dir.is_dir():
            for name in filenames:
                for match in sorted(chunks_dir.glob(f"*/*/*/{name}")):
                    if match.is_file() and digest(match) == expected_sha:
                        return match
    for directory in search_dirs:
        for name in filenames:
            cand = directory / name
            if cand.is_file() and digest(cand) == expected_sha:
                return cand
    return None


def fetch_verified_font_asset(url: str, dest: Path, expected_sha: str, cache_names: tuple[str, ...]) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not dest.exists() or digest(dest) != expected_sha:
        cached = _find_cached_asset(cache_names, expected_sha)
        if cached is not None:
            shutil.copyfile(cached, dest)
        else:
            with urllib.request.urlopen(url, timeout=60) as resp:
                dest.write_bytes(resp.read())
    if digest(dest) != expected_sha:
        raise ValueError(f"WOLF_BUILD_INPUT_HASH_MISMATCH: {dest.name}")


def fetch_verified_soundfont(dest: Path) -> None:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if not dest.exists() or digest(dest) != SOUNDFONT_SHA256:
        candidates: list[Path] = []
        env_path = os.environ.get("WOLF_SOUNDFONT_PATH")
        if env_path:
            candidates.append(Path(env_path))
        candidates.append(Path("/usr/share/sounds/sf2/TimGM6mb.sf2"))
        for parent in ROOT.parents:
            chunks_dir = parent / ".cache/runtime-providers/chunks"
            if chunks_dir.is_dir():
                candidates.extend(sorted(chunks_dir.glob("*/*/*/soundfont.sf2")))
            sf_cache = parent / "project/retrom-core/xsystem35-sdl2/dist/retrom-inputs/soundfont/TimGM6mb.sf2"
            candidates.append(sf_cache)
        found = next((c for c in candidates if c.is_file() and digest(c) == SOUNDFONT_SHA256), None)
        if found is not None:
            shutil.copyfile(found, dest)
        else:
            url = (
                f"https://raw.githubusercontent.com/musescore/musescore-old/"
                f"{SOUNDFONT_COMMIT}/mscore/share/sound/TimGM6mb.sf2"
            )
            with urllib.request.urlopen(url, timeout=60) as resp:
                dest.write_bytes(resp.read())
    if digest(dest) != SOUNDFONT_SHA256:
        raise ValueError(f"WOLF_BUILD_INPUT_HASH_MISMATCH: {dest.name}")


def resolve_wasm_bindgen() -> str:
    env_bin = os.environ.get("WASM_BINDGEN")
    if env_bin:
        return env_bin
    in_path = shutil.which("wasm-bindgen")
    if in_path:
        try:
            ver = subprocess.check_output([in_path, "--version"]).decode("utf-8").strip()
            if ver == f"wasm-bindgen {WASM_BINDGEN_VERSION}":
                return in_path
        except Exception:
            pass
    for parent in ROOT.parents:
        cand = (
            parent
            / f"tools/wasm-bindgen/{WASM_BINDGEN_VERSION}-linux-x64/"
            f"wasm-bindgen-{WASM_BINDGEN_VERSION}-x86_64-unknown-linux-musl/wasm-bindgen"
        )
        if cand.is_file():
            return str(cand)
    return "wasm-bindgen"


ESM_NAMED_IMPORT_RE = re.compile(
    r"""^[ \t]*import\s*\{([^}]*)\}\s*from\s*(["'])(\./(?:[A-Za-z0-9_-]+/)*[A-Za-z0-9_-]+\.mjs)\2\s*;?[ \t]*$""",
    re.MULTILINE,
)
ESM_EXPORT_DECL_RE = re.compile(
    r"^[ \t]*export[ \t]+((?:async[ \t]+)?function\*?[ \t]+|const[ \t]+|let[ \t]+|var[ \t]+|class[ \t]+)([A-Za-z_$][A-Za-z0-9_$]*)\b",
    re.MULTILINE,
)
ESM_SPECIFIER_RE = re.compile(
    r"^(?P<orig>[A-Za-z_$][A-Za-z0-9_$]*)(?:\s+as\s+(?P<alias>[A-Za-z_$][A-Za-z0-9_$]*))?$"
)
STATIC_IMPORT_RE = re.compile(
    r"""(?:^[ \t]*|[;{}][ \t]*)import(?:\s*(?:\{|\*|["'])|\s+[A-Za-z_$])""",
    re.MULTILINE,
)
STATIC_EXPORT_RE = re.compile(r"(?:^[ \t]*|[;{}][ \t]*)export(?:\s|\{|\*)", re.MULTILINE)
DYNAMIC_IMPORT_RE = re.compile(r"(?<![.\w$])\bimport\s*\(([^)]*)\)")
ANNOTATED_RUNTIME_IMPORT_ARG_RE = re.compile(
    r"^\s*/\*\s*@vite-ignore\s*\*/\s*[A-Za-z_$][A-Za-z0-9_$.]*\s*$"
)
_REGEX_PREV_KEYWORDS = frozenset(
    {"return", "case", "throw", "in", "of", "typeof", "void", "delete", "new", "yield", "await", "else", "do"}
)


def _mask_js_for_syntax_scan(src: str) -> str:
    """Replace comments (except `@vite-ignore`), strings, template text, and regexes for safe ESM scanning."""
    out: list[str] = []
    n = len(src)
    i = 0
    last_sig = ""
    last_word = ""
    template_braces: list[int] = []

    def can_start_regex() -> bool:
        if not last_sig:
            return True
        if last_sig in "([{,;:=!?&|^~+-*%<>":
            return True
        return last_word in _REGEX_PREV_KEYWORDS

    def scan_template_body(pos: int) -> int:
        while pos < n:
            c = src[pos]
            if c == "\\":
                pos += 2
                continue
            if c == "$" and pos + 1 < n and src[pos + 1] == "{":
                out.append("${")
                template_braces.append(1)
                return pos + 2
            if c == "\n":
                out.append("\n")
            if c == "`":
                out.append("`")
                return pos + 1
            pos += 1
        return pos

    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch == "/" and nxt == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        if ch == "/" and nxt == "*":
            end = src.find("*/", i + 2)
            if end == -1:
                break
            block = src[i : end + 2]
            if re.fullmatch(r"/\*\s*@vite-ignore\s*\*/", block):
                out.append(block)
            else:
                out.append("\n" * block.count("\n"))
            i = end + 2
            continue
        if ch in ("'", '"'):
            quote = ch
            out.append(quote)
            i += 1
            while i < n:
                c = src[i]
                if c == "\\":
                    i += 2
                    continue
                if c == "\n":
                    out.append("\n")
                if c == quote:
                    i += 1
                    break
                i += 1
            out.append(quote)
            last_sig = quote
            last_word = ""
            continue
        if ch == "`":
            out.append("`")
            i = scan_template_body(i + 1)
            last_sig = "`"
            last_word = ""
            continue
        if ch == "{" and template_braces:
            template_braces[-1] += 1
            out.append(ch)
            last_sig = ch
            last_word = ""
            i += 1
            continue
        if ch == "}" and template_braces:
            template_braces[-1] -= 1
            out.append(ch)
            if template_braces[-1] == 0:
                template_braces.pop()
                i = scan_template_body(i + 1)
                last_sig = "`"
                last_word = ""
                continue
            last_sig = ch
            last_word = ""
            i += 1
            continue
        if ch == "/" and can_start_regex():
            out.append("/")
            i += 1
            in_class = False
            while i < n:
                c = src[i]
                if c == "\\":
                    i += 2
                    continue
                if c == "[":
                    in_class = True
                elif c == "]":
                    in_class = False
                elif c == "/" and not in_class:
                    i += 1
                    break
                elif c == "\n":
                    out.append("\n")
                    i += 1
                    break
                i += 1
            out.append(" /")
            last_sig = "/"
            last_word = ""
            continue
        out.append(ch)
        if ch.isalnum() or ch in ("_", "$"):
            start = i
            i += 1
            while i < n and (src[i].isalnum() or src[i] in ("_", "$")):
                out.append(src[i])
                i += 1
            last_word = src[start:i]
            last_sig = last_word[-1]
            continue
        if not ch.isspace():
            last_sig = ch
            last_word = ""
        i += 1
    return "".join(out)


def assert_no_forbidden_bundle_imports(
    src: str,
    label: str,
    *,
    allow_exports: bool,
    allow_annotated_runtime_import: bool,
) -> None:
    """Enforce zero static imports, forbidden dynamic imports, and (optionally) zero exports."""
    masked = _mask_js_for_syntax_scan(src)
    if STATIC_IMPORT_RE.search(masked):
        raise ValueError(f"WOLF_BUNDLE_RESIDUAL_IMPORT: {label}")
    if not allow_exports and STATIC_EXPORT_RE.search(masked):
        raise ValueError(f"WOLF_BUNDLE_RESIDUAL_EXPORT: {label}")
    for m in DYNAMIC_IMPORT_RE.finditer(masked):
        if allow_annotated_runtime_import and ANNOTATED_RUNTIME_IMPORT_ARG_RE.fullmatch(m.group(1)):
            continue
        raise ValueError(f"WOLF_BUNDLE_DYNAMIC_IMPORT_FORBIDDEN: {label}: {m.group(0)}")


def _parse_import_specifiers(raw_specifiers: str, entry_label: str) -> list[tuple[str, str]]:
    cleaned = re.sub(r"//[^\n]*", "", raw_specifiers)
    cleaned = re.sub(r"/\*[\s\S]*?\*/", "", cleaned)
    parts = [part.strip() for part in cleaned.split(",")]
    if parts and parts[-1] == "":
        parts.pop()
    if not parts:
        raise ValueError(f"WOLF_BUNDLE_EMPTY_IMPORT_SPECIFIERS: {entry_label}")
    specifiers: list[tuple[str, str]] = []
    seen_locals: set[str] = set()
    for part in parts:
        m = ESM_SPECIFIER_RE.fullmatch(part)
        if not m:
            raise ValueError(f"WOLF_BUNDLE_INVALID_IMPORT_SPECIFIER: {entry_label}: {part!r}")
        orig = m.group("orig")
        local = m.group("alias") or orig
        if local in seen_locals:
            raise ValueError(f"WOLF_BUNDLE_DUPLICATE_LOCAL_BINDING: {entry_label}: {local}")
        seen_locals.add(local)
        specifiers.append((orig, local))
    return specifiers


def find_esm_helper_imports(entry_src: str) -> list[str]:
    """Return every relative `./...mjs` module path imported by a named ESM import statement."""
    return [m.group(3) for m in ESM_NAMED_IMPORT_RE.finditer(entry_src)]


def inline_esm_helpers(
    entry_src: str,
    *,
    base_dir: Path,
    allowed_prefixes: tuple[str, ...],
    entry_label: str,
    allow_annotated_runtime_import: bool = False,
    require_at_least_one: bool = True,
    check_syntax: bool = True,
) -> tuple[str, list[str]]:
    """Deterministically inline single-level named ESM helper imports into isolated IIFE bindings."""
    inlined_paths: list[str] = []
    resolved_base = base_dir.resolve()

    def repl(match: re.Match[str]) -> str:
        specifiers = _parse_import_specifiers(match.group(1), entry_label)
        rel_path = match.group(3)
        if not any(
            rel_path == prefix or (prefix.endswith("/") and rel_path.startswith(prefix))
            for prefix in allowed_prefixes
        ):
            raise ValueError(f"WOLF_BUNDLE_DISALLOWED_HELPER_PATH: {entry_label}: {rel_path}")
        helper_path = (base_dir / rel_path.removeprefix("./")).resolve()
        if not helper_path.is_relative_to(resolved_base) or not helper_path.is_file():
            raise ValueError(f"WOLF_BUNDLE_MISSING_HELPER: {entry_label}: {rel_path}")
        if check_syntax:
            run("node", "--check", str(helper_path))
        helper_src = helper_path.read_text(encoding="utf-8")
        helper_masked = _mask_js_for_syntax_scan(helper_src)
        if STATIC_IMPORT_RE.search(helper_masked):
            raise ValueError(f"WOLF_BUNDLE_NESTED_HELPER_IMPORT: {rel_path}")
        for dm in DYNAMIC_IMPORT_RE.finditer(helper_masked):
            if allow_annotated_runtime_import and ANNOTATED_RUNTIME_IMPORT_ARG_RE.fullmatch(dm.group(1)):
                continue
            raise ValueError(f"WOLF_BUNDLE_DYNAMIC_IMPORT_FORBIDDEN: {rel_path}: {dm.group(0)}")

        exported_names: set[str] = set()

        def strip_export(em: re.Match[str]) -> str:
            exported_names.add(em.group(2))
            return em.group(1) + em.group(2)

        stripped = ESM_EXPORT_DECL_RE.sub(strip_export, helper_src)
        stripped_masked = _mask_js_for_syntax_scan(stripped)
        if STATIC_IMPORT_RE.search(stripped_masked) or STATIC_EXPORT_RE.search(stripped_masked):
            raise ValueError(f"WOLF_BUNDLE_UNSUPPORTED_HELPER_EXPORT: {rel_path}")

        for orig, _ in specifiers:
            if orig not in exported_names:
                raise ValueError(f"WOLF_BUNDLE_MISSING_HELPER_EXPORT: {rel_path}: {orig}")

        return_names = ", ".join(dict.fromkeys(orig for orig, _ in specifiers))
        destructure = ", ".join(
            orig if local == orig else f"{orig}: {local}" for orig, local in specifiers
        )
        inlined_paths.append(rel_path)
        return (
            f"// Bundled helper: {rel_path}\n"
            f"const {{{destructure}}} = (() => {{\n"
            f"{stripped.rstrip()}\n"
            f"  return {{{return_names}}};\n"
            f"}})();"
        )

    result = ESM_NAMED_IMPORT_RE.sub(repl, entry_src)
    if require_at_least_one and not inlined_paths:
        raise ValueError(f"WOLF_BUNDLE_MISSING_HELPER_IMPORTS: {entry_label}")
    return result, inlined_paths


def bundle_wolf_mjs(out_path: Path) -> None:
    """Bundle local `./dialogs.mjs` / `./host/*.mjs` helpers and `ogv-worker.mjs` into `wolf.mjs`."""
    web_dir = ROOT / "platform/web"
    wolf_src = (web_dir / "wolf.mjs").read_text(encoding="utf-8")
    ogv_worker_path = web_dir / "ogv-worker.mjs"
    run("node", "--check", str(ogv_worker_path))
    ogv_worker_raw = ogv_worker_path.read_text(encoding="utf-8")
    assert_no_forbidden_bundle_imports(
        ogv_worker_raw,
        "ogv-worker.mjs",
        allow_exports=False,
        allow_annotated_runtime_import=False,
    )
    ogv_worker_src = JS_BANNER + ogv_worker_raw

    inlined_wolf, inlined_helpers = inline_esm_helpers(
        wolf_src,
        base_dir=web_dir,
        allowed_prefixes=("./dialogs.mjs", "./host/"),
        entry_label="wolf.mjs",
        allow_annotated_runtime_import=False,
        require_at_least_one=True,
    )
    if "./dialogs.mjs" not in inlined_helpers:
        raise ValueError("WOLF_BUNDLE_MISSING_DIALOGS_IMPORT")
    ogv_placeholder = "const OGV_WORKER_BUNDLED_SOURCE = null;"
    if ogv_placeholder not in inlined_wolf:
        raise ValueError("WOLF_BUNDLE_MISSING_OGV_WORKER_PLACEHOLDER")

    bundled = JS_BANNER + inlined_wolf.replace(
        ogv_placeholder,
        "const OGV_WORKER_BUNDLED_SOURCE = " + json.dumps(ogv_worker_src, ensure_ascii=False) + ";",
        1,
    )
    assert_no_forbidden_bundle_imports(
        bundled,
        "wolf.mjs",
        allow_exports=True,
        allow_annotated_runtime_import=False,
    )
    out_path.write_text(bundled, encoding="utf-8", newline="\n")
    run("node", "--check", str(out_path))


def bundle_wolf_worker_mjs(bindgen_js: Path, out_path: Path) -> None:
    """Bundle wasm-bindgen's wolf_web.js and `./worker/*.mjs` helpers into `wolf-worker.mjs`."""
    web_dir = ROOT / "platform/web"
    glue_src = bindgen_js.read_text(encoding="utf-8")
    worker_src = (web_dir / "wolf-worker.mjs").read_text(encoding="utf-8")
    inlined_worker_src, _ = inline_esm_helpers(
        worker_src,
        base_dir=web_dir,
        allowed_prefixes=("./worker/", "./host/"),
        entry_label="wolf-worker.mjs",
        allow_annotated_runtime_import=True,
        require_at_least_one=True,
    )

    if "export class WolfWebSession" not in glue_src or "export { initSync, __wbg_init as default };" not in glue_src:
        raise ValueError("WOLF_BINDGEN_GLUE_UNEXPECTED_EXPORTS")

    inlined_glue = glue_src.replace("export class WolfWebSession", "class WolfWebSession", 1)
    inlined_glue = inlined_glue.replace("export function host_abi", "function host_abi", 1)
    inlined_glue = inlined_glue.replace(
        "export { initSync, __wbg_init as default };",
        "globalThis.__wolfBundledWasmInit = __wbg_init;\n"
        "globalThis.__wolfBundledWolfWebSession = WolfWebSession;",
        1,
    )
    assert_no_forbidden_bundle_imports(
        inlined_glue,
        "wolf_web.js",
        allow_exports=False,
        allow_annotated_runtime_import=False,
    )

    bundled = (
        JS_BANNER
        + "// Bundled wasm-bindgen 0.2.130 bindings for wolf-web.\n"
        + "(() => {\n"
        + inlined_glue.rstrip()
        + "\n})();\n\n"
        + inlined_worker_src
    )
    assert_no_forbidden_bundle_imports(
        bundled,
        "wolf-worker.mjs",
        allow_exports=False,
        allow_annotated_runtime_import=True,
    )
    out_path.write_text(bundled, encoding="utf-8", newline="\n")
    run("node", "--check", str(out_path))


def _is_source_archive_input(name: str) -> bool:
    if name.startswith(("dist/", "target/", "build/", ".local/", ".artifacts/", "node_modules/")):
        return False
    if "/__pycache__/" in f"/{name}" or name.endswith(".pyc"):
        return False
    lower = name.lower()
    if lower.endswith((".wolf", ".zip", ".7z", ".rar", ".exe", ".dll", ".sav", ".mp3", ".ogg", ".wav", ".sf2", ".sf3", ".ttf", ".otf", ".ttc")):
        return False
    return (
        name.startswith(("crates/", "docs/", "platform/web/", "scripts/", ".github/"))
        or name in {
            "Cargo.toml",
            "Cargo.lock",
            "LICENSE",
            "README.md",
            "RETROM.md",
            "AGENTS.md",
            "retrom-fork.json",
            ".gitignore",
        }
    )


def write_source_archive(output: Path, identity: dict) -> None:
    files = [name for name in sources() if _is_source_archive_input(name) and (ROOT / name).is_file()]
    meta = {
        "branch": identity["branch"],
        "commit": identity["commit"],
        "dirty": identity["dirty"],
        "files": files,
        "rows": identity["rows"],
    }
    entries: dict[str, bytes] = {
        "wolf-web/" + name: (ROOT / name).read_bytes() for name in files
    }
    entries["wolf-web/.retrom-source.json"] = (
        json.dumps(meta, sort_keys=True, indent=2, ensure_ascii=False) + "\n"
    ).encode("utf-8")
    write_deterministic_tar_gz(output, entries)


def build_candidate(output: Path) -> dict:
    if not output.is_absolute() or output.is_symlink():
        raise ValueError("WOLF_EMPTY_ABSOLUTE_OUTPUT_REQUIRED")
    if output.exists():
        if not output.is_dir() or any(output.iterdir()):
            raise ValueError("WOLF_EMPTY_ABSOLUTE_OUTPUT_REQUIRED")
    else:
        output.mkdir(parents=True, exist_ok=True)

    identity = source_identity()

    font_dir = ROOT / "dist/retrom-inputs/font"
    font_path = font_dir / "NotoSansSC.ttf"
    ofl_path = font_dir / "OFL.txt"
    fetch_verified_font_asset(
        f"https://raw.githubusercontent.com/notofonts/noto-cjk/{FONT_COMMIT}/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf",
        font_path,
        FONT_SHA256,
        ("NotoSansCJKsc-Regular.otf", "NotoSansSC.ttf", "font.ttf"),
    )
    fetch_verified_font_asset(
        f"https://raw.githubusercontent.com/notofonts/noto-cjk/{FONT_COMMIT}/Sans/LICENSE",
        ofl_path,
        FONT_LICENSE_SHA256,
        ("OFL.txt", "FONT-OFL.txt", "LICENSE"),
    )
    sf2_path = ROOT / "dist/retrom-inputs/soundfont/TimGM6mb.sf2"
    fetch_verified_soundfont(sf2_path)
    sf2_license_path = ROOT / ".github/rpg-runtime/licenses/SOUNDFONT-GPL-2.0.txt"
    if not sf2_license_path.is_file() or digest(sf2_license_path) != SOUNDFONT_LICENSE_SHA256:
        raise ValueError("WOLF_SOUNDFONT_LICENSE_HASH_MISMATCH")

    cargo_home = Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))).resolve()
    target_dir = Path(os.environ.get("CARGO_TARGET_DIR", str(ROOT / "target"))).resolve()
    env = dict(
        os.environ,
        CARGO_PROFILE_RELEASE_OPT_LEVEL="s",
        CARGO_PROFILE_RELEASE_LTO="thin",
        RUSTFLAGS=(
            f"--remap-path-prefix={ROOT}=. "
            f"--remap-path-prefix={cargo_home}=/cargo "
            f"--remap-path-prefix={target_dir}=/target"
        ),
    )
    jobs = os.environ.get("WOLF_BUILD_JOBS", "6")
    run(
        "cargo",
        "build",
        "--locked",
        "--release",
        "--target",
        "wasm32-unknown-unknown",
        "-p",
        "wolf-web",
        "-j",
        jobs,
        env=env,
    )
    wasm_artifact = target_dir / "wasm32-unknown-unknown/release/wolf_web.wasm"
    if not wasm_artifact.is_file():
        raise ValueError(f"WOLF_WASM_ARTIFACT_MISSING: {wasm_artifact}")

    # Build standalone lazy-loaded Ogg Theora/Vorbis WASM sidecar at opt-level=3 for smooth
    # real-time 1080p48 / 720p60 4:4:4 decoding without adding any bytes to wolf_bg.wasm.
    ogv_env = dict(env, CARGO_PROFILE_RELEASE_OPT_LEVEL="3")
    run(
        "cargo",
        "build",
        "--locked",
        "--release",
        "--target",
        "wasm32-unknown-unknown",
        "-p",
        "wolf-ogv",
        "-j",
        jobs,
        env=ogv_env,
    )
    ogv_wasm_artifact = target_dir / "wasm32-unknown-unknown/release/wolf_ogv.wasm"
    if not ogv_wasm_artifact.is_file():
        raise ValueError(f"WOLF_OGV_WASM_ARTIFACT_MISSING: {ogv_wasm_artifact}")

    bindgen = resolve_wasm_bindgen()
    bindgen_ver = subprocess.check_output([bindgen, "--version"]).decode("utf-8").strip()
    if bindgen_ver != f"wasm-bindgen {WASM_BINDGEN_VERSION}":
        raise ValueError(f"WOLF_WASM_BINDGEN_VERSION_MISMATCH: {bindgen_ver}")

    tmp_dir = Path(tempfile.mkdtemp(prefix="wolf-web-candidate-"))
    try:
        pkg_dir = tmp_dir / "pkg"
        dist_dir = tmp_dir / "dist"
        pkg_dir.mkdir(parents=True)
        dist_dir.mkdir(parents=True)

        run(bindgen, str(wasm_artifact), "--target", "web", "--out-dir", str(pkg_dir))

        # 7 self-contained browser files (`font.ttf`, `soundfont.sf2`, and `wolf-ogv.wasm` are lazy-loaded on demand)
        bundle_wolf_mjs(dist_dir / "wolf.mjs")
        bundle_wolf_worker_mjs(pkg_dir / "wolf_web.js", dist_dir / "wolf-worker.mjs")
        shutil.copyfile(pkg_dir / "wolf_web_bg.wasm", dist_dir / "wolf_bg.wasm")
        shutil.copyfile(ogv_wasm_artifact, dist_dir / "wolf-ogv.wasm")
        shutil.copyfile(ROOT / "platform/web/audio-worklet.mjs", dist_dir / "audio-worklet.mjs")
        shutil.copyfile(font_path, dist_dir / "font.ttf")
        shutil.copyfile(sf2_path, dist_dir / "soundfont.sf2")

        # 5 support & license files
        shutil.copyfile(ROOT / "LICENSE", dist_dir / "LICENSE")
        shutil.copyfile(ofl_path, dist_dir / "FONT-OFL.txt")
        shutil.copyfile(sf2_license_path, dist_dir / "SOUNDFONT-GPL-2.0.txt")
        packages = dependency_graph()
        write_notices(dist_dir / "THIRD-PARTY-NOTICES.md", packages)
        write_source_archive(dist_dir / "wolf-source.tar.gz", identity)

        expected_dist = sorted((*BROWSER_FILES, *SUPPORT_FILES), key=lambda s: s.encode("utf-8"))
        manifest_rows = []
        tar_entries: dict[str, bytes] = {}
        for rel in expected_dist:
            payload = (dist_dir / rel).read_bytes()
            tar_entries[rel] = payload
            manifest_rows.append(
                {
                    "path": rel,
                    "size": len(payload),
                    "sha256": sha256_bytes(payload),
                }
            )
        build_manifest = (
            json.dumps({"format": ADAPTER_ABI, "files": manifest_rows}, indent=2, ensure_ascii=False)
            + "\n"
        ).encode("utf-8")
        tar_entries["build.json"] = build_manifest

        archive_path = tmp_dir / "wolf-web.tar.gz"
        write_deterministic_tar_gz(archive_path, tar_entries)

        license_copy = tmp_dir / "wolf-web-LICENSE.txt"
        shutil.copyfile(ROOT / "LICENSE", license_copy)

        if source_identity()["sourceTreeSha256"] != identity["sourceTreeSha256"]:
            raise ValueError("WOLF_SOURCE_CHANGED_DURING_BUILD")

        file_rows = []
        for filename in CANDIDATE_ASSETS:
            src = tmp_dir / filename
            dst = output / filename
            shutil.copyfile(src, dst)
            file_rows.append(
                {
                    "filename": filename,
                    "sizeBytes": dst.stat().st_size,
                    "sha256": digest(dst),
                }
            )

        descriptor = {
            "schemaVersion": 1,
            "kind": "RETROM_CORE_CANDIDATE_V1",
            "coreId": CORE_ID,
            "repository": REPOSITORY,
            "branch": identity["branch"],
            "commit": identity["commit"],
            "dirty": identity["dirty"],
            "sourceTreeSha256": identity["sourceTreeSha256"],
            "adapterAbi": ADAPTER_ABI,
            "files": file_rows,
        }
        (output / "retrom-core-candidate.json").write_text(
            json.dumps(descriptor, sort_keys=True, indent=2, ensure_ascii=False) + "\n",
            encoding="utf-8",
            newline="\n",
        )
        return descriptor
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def main() -> None:
    if len(sys.argv) == 2 and sys.argv[1] in ("-h", "--help"):
        print("Usage: build_retrom_candidate.py <absolute-empty-output-dir>")
        return
    if len(sys.argv) != 2:
        raise SystemExit("Usage: build_retrom_candidate.py <absolute-empty-output-dir>")
    descriptor = build_candidate(Path(sys.argv[1]))
    print(
        json.dumps(
            {
                "coreId": descriptor["coreId"],
                "adapterAbi": descriptor["adapterAbi"],
                "commit": descriptor["commit"],
                "files": descriptor["files"],
            },
            indent=2,
        )
    )


if __name__ == "__main__":
    main()
