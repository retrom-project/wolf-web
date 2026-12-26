#!/usr/bin/env python3
"""Collect the locked wasm32-unknown-unknown dependency graph and generate deterministic THIRD-PARTY-NOTICES.md."""
from __future__ import annotations

import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]

FONT_COMMIT = "f8d157532fbfaeda587e826d4cd5b21a49186f7c"
FONT_SHA256 = "2c76254f6fc379fddfce0a7e84fb5385bb135d3e399294f6eeb6680d0365b74b"
FONT_LICENSE_SHA256 = "6a73f9541c2de74158c0e7cf6b0a58ef774f5a780bf191f2d7ec9cc53efe2bf2"

SOUNDFONT_COMMIT = "90c33ef9d87b3f5ff92efd3b07d89eb455fb1fef"
SOUNDFONT_SHA256 = "c5378b62028c920cb11e4803327983fee2f2cdff5dc89c708e39da417e51c854"
SOUNDFONT_LICENSE_SHA256 = "dcc100d4161cc0b7177545ab6e47216f84857cda3843847c792a25289852dcaa"


def dependency_graph() -> list[dict]:
    """Return sorted cargo metadata packages selected by `wolf-web` and `wolf-ogv` for `wasm32-unknown-unknown`."""
    metadata = json.loads(
        subprocess.check_output(
            [
                "cargo",
                "metadata",
                "--locked",
                "--format-version=1",
                "--filter-platform",
                "wasm32-unknown-unknown",
            ],
            cwd=ROOT,
        )
    )
    selected: set[tuple[str, str]] = set()
    for crate_pkg in ("wolf-web", "wolf-ogv"):
        tree = subprocess.check_output(
            [
                "cargo",
                "tree",
                "--locked",
                "-p",
                crate_pkg,
                "--target",
                "wasm32-unknown-unknown",
                "--prefix",
                "none",
                "--format",
                "{p}",
            ],
            cwd=ROOT,
        ).decode("utf-8")
        for raw_line in tree.splitlines():
            line = raw_line.strip()
            if not line:
                continue
            parts = line.removesuffix(" (*)").split()
            if len(parts) >= 2:
                selected.add((parts[0], parts[1]))

    packages = [
        pkg
        for pkg in metadata["packages"]
        if (pkg["name"], "v" + pkg["version"]) in selected
    ]
    packages.sort(key=lambda p: (p["name"], p["version"]))
    return packages


def _find_license_files(folder: Path, package: dict) -> list[Path]:
    found: set[Path] = set()
    if folder.is_dir():
        for path in sorted(folder.iterdir()):
            if path.is_file() and not path.is_symlink():
                upper = path.name.upper()
                if upper.startswith(("LICENSE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE")):
                    found.add(path)
    if package.get("license_file"):
        explicit = folder / package["license_file"]
        if explicit.is_file() and not explicit.is_symlink():
            found.add(explicit)
    return sorted(found, key=lambda p: p.name)


def write_notices(output: Path, packages: list[dict]) -> None:
    """Write deterministic THIRD-PARTY-NOTICES.md covering bundled font and all locked wasm32 crates."""
    sections: list[str] = [
        "# Third-Party Notices (`wolf-web`)\n",
        "`wolf-web` itself is licensed under the Mozilla Public License 2.0 (see `LICENSE` and `wolf-source.tar.gz`).\n",
        "## Bundled fallback font (`font.ttf`)\n",
        "- Asset: `NotoSansCJKsc-Regular.otf` (`font.ttf`)\n"
        f"- Source: `https://raw.githubusercontent.com/notofonts/noto-cjk/{FONT_COMMIT}/Sans/OTF/SimplifiedChinese/NotoSansCJKsc-Regular.otf`\n"
        f"- SHA-256: `{FONT_SHA256}`\n"
        f"- License: SIL Open Font License 1.1 (see `FONT-OFL.txt`, SHA-256 `{FONT_LICENSE_SHA256}`)\n",
        "## Bundled General MIDI SoundFont (`soundfont.sf2`, lazy-loaded on MIDI playback)\n",
        "- Asset: `TimGM6mb.sf2` (`soundfont.sf2`, independent data file loaded lazily at runtime)\n"
        "- Copyright: (C) 2004 Tim Brechbill, 2010 David Bolton (MuseScore)\n"
        f"- Source: `https://raw.githubusercontent.com/musescore/musescore-old/{SOUNDFONT_COMMIT}/mscore/share/sound/TimGM6mb.sf2`\n"
        f"- SHA-256: `{SOUNDFONT_SHA256}`\n"
        f"- License: GNU General Public License v2.0 (see `SOUNDFONT-GPL-2.0.txt`, SHA-256 `{SOUNDFONT_LICENSE_SHA256}`)\n",
        "## Locked WebAssembly dependency graph (`wolf-web` + lazy `wolf-ogv`, `wasm32-unknown-unknown`)\n",
        "These crates are selected from the locked build graph for `wolf-web` and the lazy-loaded `wolf-ogv` Theora/Vorbis decoder (including build/proc-macro dependencies).\n",
    ]

    texts: dict[str, str] = {}
    root_license = (ROOT / "LICENSE").read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n")

    for pkg in packages:
        name = pkg["name"]
        version = pkg["version"]
        label = f"{name} {version}"
        is_local = pkg["source"] is None
        license_expr = pkg.get("license") or ("MPL-2.0" if is_local else None)
        if not license_expr:
            raise ValueError(f"WOLF_LICENSE_UNDECLARED: {label}")

        raw_source = pkg.get("source") or ""
        if raw_source.startswith("registry+"):
            source_desc = f"https://crates.io/api/v1/crates/{name}/{version}/download"
        elif raw_source:
            source_desc = raw_source
        else:
            source_desc = "this source archive (`wolf-source.tar.gz`)"

        sections.append(f"### {label}\n\n- License: `{license_expr}`\n- Source: {source_desc}\n")

        if is_local:
            sections.append("- License text: `LICENSE` (MPL-2.0)\n")
            continue

        folder = Path(pkg["manifest_path"]).parent
        license_files = _find_license_files(folder, pkg)
        for path in license_files:
            content = path.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip()
            if not content or content == root_license.strip():
                continue
            existing_key = next((k for k, v in texts.items() if v == content), None)
            if existing_key is None:
                existing_key = f"{name}-{version}/{path.name}"
                texts[existing_key] = content
            sections.append(f"- License text: `{existing_key}`\n")

    if texts:
        sections.append("## Collected third-party license texts\n")
        for key, body in sorted(texts.items()):
            sections.append(f"### {key}\n\n```text\n{body}\n```\n")

    output.write_text("\n".join(sections).rstrip() + "\n", encoding="utf-8", newline="\n")
