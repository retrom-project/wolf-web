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


def bundle_wolf_mjs(out_path: Path) -> None:
    """Bundle platform/web/dialogs.mjs and platform/web/ogv-worker.mjs directly into platform/web/wolf.mjs (zero relative imports)."""
    wolf_src = (ROOT / "platform/web/wolf.mjs").read_text(encoding="utf-8")
    dialogs_src = (ROOT / "platform/web/dialogs.mjs").read_text(encoding="utf-8")
    ogv_worker_path = ROOT / "platform/web/ogv-worker.mjs"
    run("node", "--check", str(ogv_worker_path))
    ogv_worker_src = JS_BANNER + ogv_worker_path.read_text(encoding="utf-8")

    import_line = 'import {createDialogController} from "./dialogs.mjs";'
    if import_line not in wolf_src:
        raise ValueError("WOLF_BUNDLE_MISSING_DIALOGS_IMPORT")
    if "export function createDialogController(" not in dialogs_src:
        raise ValueError("WOLF_BUNDLE_INVALID_DIALOGS_SOURCE")
    ogv_placeholder = "const OGV_WORKER_BUNDLED_SOURCE = null;"
    if ogv_placeholder not in wolf_src:
        raise ValueError("WOLF_BUNDLE_MISSING_OGV_WORKER_PLACEHOLDER")

    inlined_dialogs = dialogs_src.replace(
        "export function createDialogController(",
        "function createDialogController(",
        1,
    )
    inlined_block = (
        "const createDialogController = (() => {\n"
        + inlined_dialogs.rstrip()
        + "\n  return createDialogController;\n})();"
    )
    bundled = JS_BANNER + wolf_src.replace(import_line, inlined_block, 1).replace(
        ogv_placeholder,
        "const OGV_WORKER_BUNDLED_SOURCE = " + json.dumps(ogv_worker_src, ensure_ascii=False) + ";",
        1,
    )
    if re.search(r"^\s*import\b", bundled, re.MULTILINE):
        raise ValueError("WOLF_BUNDLE_CONTAINS_RESIDUAL_IMPORT: wolf.mjs")
    out_path.write_text(bundled, encoding="utf-8", newline="\n")
    run("node", "--check", str(out_path))


WORKER_HELPER_IMPORT_RE = re.compile(
    r'^import\s*\{([^}]+)\}\s*from\s*"(\./worker/[a-z0-9_-]+\.mjs)";\s*$',
    re.MULTILINE,
)
WORKER_EXPORT_DECL_RE = re.compile(
    r"^export\s+((?:async\s+)?function|const|let|var|class)\b",
    re.MULTILINE,
)


def _inline_worker_helper_imports(worker_src: str) -> str:
    """Deterministically inline pure-ESM `./worker/*.mjs` imports into isolated IIFE bindings."""
    inlined_count = 0

    def repl(match: re.Match[str]) -> str:
        nonlocal inlined_count
        names = [part.strip() for part in match.group(1).split(",") if part.strip()]
        rel_path = match.group(2)
        if not names or any(not re.fullmatch(r"[A-Za-z_$][A-Za-z0-9_$]*", name) for name in names):
            raise ValueError(f"WOLF_BUNDLE_INVALID_WORKER_IMPORT_NAMES: {match.group(0)}")
        helper_path = ROOT / "platform/web" / rel_path.removeprefix("./")
        if not helper_path.is_file():
            raise ValueError(f"WOLF_BUNDLE_MISSING_WORKER_HELPER: {rel_path}")
        run("node", "--check", str(helper_path))
        helper_src = helper_path.read_text(encoding="utf-8")
        if re.search(r"^\s*import\b", helper_src, re.MULTILINE):
            raise ValueError(f"WOLF_BUNDLE_NESTED_WORKER_IMPORT: {rel_path}")
        stripped = WORKER_EXPORT_DECL_RE.sub(r"\1", helper_src)
        if re.search(r"^\s*(?:import|export)\b", stripped, re.MULTILINE):
            raise ValueError(f"WOLF_BUNDLE_RESIDUAL_HELPER_SYNTAX: {rel_path}")
        binding_list = ", ".join(names)
        inlined_count += 1
        return (
            f"// Bundled helper: {rel_path}\n"
            f"const {{{binding_list}}} = (() => {{\n"
            f"{stripped.rstrip()}\n"
            f"  return {{{binding_list}}};\n"
            f"}})();"
        )

    result = WORKER_HELPER_IMPORT_RE.sub(repl, worker_src)
    if inlined_count == 0:
        raise ValueError("WOLF_BUNDLE_MISSING_WORKER_IMPORTS")
    return result


def bundle_wolf_worker_mjs(bindgen_js: Path, out_path: Path) -> None:
    """Bundle wasm-bindgen's wolf_web.js and `./worker/*.mjs` helpers into `wolf-worker.mjs`."""
    glue_src = bindgen_js.read_text(encoding="utf-8")
    worker_src = (ROOT / "platform/web/wolf-worker.mjs").read_text(encoding="utf-8")
    inlined_worker_src = _inline_worker_helper_imports(worker_src)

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

    if re.search(r"^\s*(?:import|export)\b", inlined_glue, re.MULTILINE):
        raise ValueError("WOLF_BUNDLE_RESIDUAL_GLUE_MODULE_SYNTAX")

    bundled = (
        JS_BANNER
        + "// Bundled wasm-bindgen 0.2.130 bindings for wolf-web.\n"
        + "(() => {\n"
        + inlined_glue.rstrip()
        + "\n})();\n\n"
        + inlined_worker_src
    )
    if re.search(r"^\s*(?:import|export)\b", bundled, re.MULTILINE):
        raise ValueError("WOLF_BUNDLE_CONTAINS_RESIDUAL_MODULE_SYNTAX: wolf-worker.mjs")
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
        f"https://raw.githubusercontent.com/google/fonts/{FONT_COMMIT}/ofl/notosanssc/NotoSansSC%5Bwght%5D.ttf",
        font_path,
        FONT_SHA256,
        ("NotoSansSC.ttf", "font.ttf"),
    )
    fetch_verified_font_asset(
        f"https://raw.githubusercontent.com/google/fonts/{FONT_COMMIT}/ofl/notosanssc/OFL.txt",
        ofl_path,
        FONT_LICENSE_SHA256,
        ("OFL.txt", "FONT-OFL.txt"),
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
