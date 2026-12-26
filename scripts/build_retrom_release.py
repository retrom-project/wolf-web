#!/usr/bin/env python3
"""Prepare and verify immutable `wolf-web` GitHub Release assets (`RETROM_CORE_RELEASE_V1`)."""
from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

sys.dont_write_bytecode = True

import tarfile
from pathlib import Path

from build_retrom_candidate import (
    ADAPTER_ABI,
    BROWSER_FILES,
    CANDIDATE_ASSETS,
    CORE_ID,
    REPOSITORY,
    ROOT,
    SUPPORT_FILES,
    assert_no_forbidden_bundle_imports,
    digest,
    find_esm_helper_imports,
)

TAG_RE = re.compile(r"^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(?:-rc\.([1-9][0-9]*))?$")


def parse_tag(tag: str) -> dict:
    m = TAG_RE.fullmatch(tag)
    if not m:
        raise ValueError(f"WOLF_RELEASE_TAG_INVALID: {tag}")
    return {
        "tag": tag,
        "version": tag[1:],
        "prerelease": m.group(4) is not None,
    }


def tar_listing(archive_path: Path) -> str:
    env = dict(os.environ, LC_ALL="C", TZ="UTC")
    return subprocess.check_output(
        ["tar", "--numeric-owner", "--full-time", "-tvzf", str(archive_path)],
        env=env,
    ).decode("utf-8")


def verify_candidate_pair(first: Path, second: Path, allow_dirty: bool) -> dict:
    if first.resolve() == second.resolve():
        raise ValueError("WOLF_INDEPENDENT_CANDIDATE_DIRS_REQUIRED")
    d1 = json.loads((first / "retrom-core-candidate.json").read_text(encoding="utf-8"))
    d2 = json.loads((second / "retrom-core-candidate.json").read_text(encoding="utf-8"))
    if d1 != d2:
        raise ValueError("WOLF_CANDIDATE_DESCRIPTORS_DIFFER")

    required_keys = sorted(
        [
            "schemaVersion",
            "kind",
            "coreId",
            "repository",
            "branch",
            "commit",
            "dirty",
            "sourceTreeSha256",
            "adapterAbi",
            "files",
        ]
    )
    if sorted(d1.keys()) != required_keys:
        raise ValueError("WOLF_CANDIDATE_SCHEMA_INVALID")
    if (
        d1["schemaVersion"] != 1
        or d1["kind"] != "RETROM_CORE_CANDIDATE_V1"
        or d1["coreId"] != CORE_ID
        or d1["repository"] != REPOSITORY
        or d1["adapterAbi"] != ADAPTER_ABI
        or not re.fullmatch(r"[0-9a-f]{40}", d1["commit"])
        or not re.fullmatch(r"[0-9a-f]{64}", d1["sourceTreeSha256"])
        or (not allow_dirty and d1["dirty"] is not False)
    ):
        raise ValueError("WOLF_CANDIDATE_IDENTITY_INVALID")

    expected_files = sorted(CANDIDATE_ASSETS)
    if sorted(f["filename"] for f in d1["files"]) != expected_files:
        raise ValueError("WOLF_CANDIDATE_FILE_SET_INVALID")

    for directory in (first, second):
        actual = sorted(p.name for p in directory.iterdir())
        if actual != sorted([*CANDIDATE_ASSETS, "retrom-core-candidate.json"]):
            raise ValueError(f"WOLF_CANDIDATE_DIR_UNEXPECTED_FILES: {directory}")

    for row in d1["files"]:
        for directory in (first, second):
            p = directory / row["filename"]
            if not p.is_file() or p.is_symlink():
                raise ValueError(f"WOLF_CANDIDATE_NOT_REGULAR: {p}")
            if p.stat().st_size != row["sizeBytes"] or digest(p) != row["sha256"]:
                raise ValueError(f"WOLF_CANDIDATE_HASH_MISMATCH: {p}")

    return d1


def verify_release_dir(release_dir: Path) -> dict:
    meta_path = release_dir / "wolf-web-release.json"
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    expected_dir = sorted([*CANDIDATE_ASSETS, "wolf-web-release.json"])
    if sorted(p.name for p in release_dir.iterdir()) != expected_dir:
        raise ValueError("WOLF_RELEASE_DIR_FILE_SET_INVALID")

    expected_keys = sorted(
        [
            "schemaVersion",
            "kind",
            "tag",
            "version",
            "prerelease",
            "repository",
            "coreId",
            "commit",
            "sourceTreeSha256",
            "adapterAbi",
            "license",
            "sourceUrl",
            "files",
            "reproducibility",
        ]
    )
    if sorted(meta.keys()) != expected_keys:
        raise ValueError("WOLF_RELEASE_METADATA_KEYS_INVALID")
    tag_info = parse_tag(meta["tag"])
    if (
        meta["schemaVersion"] != 1
        or meta["kind"] != "RETROM_CORE_RELEASE_V1"
        or meta["coreId"] != CORE_ID
        or meta["repository"] != REPOSITORY
        or meta["adapterAbi"] != ADAPTER_ABI
        or meta["version"] != tag_info["version"]
        or meta["prerelease"] != tag_info["prerelease"]
        or meta["license"] != "MPL-2.0"
        or meta["sourceUrl"] != f"{REPOSITORY}/tree/{meta['commit']}"
        or meta["reproducibility"]["completeBuilds"] != 2
        or meta["reproducibility"]["wholeArchiveAndLicenseIdentical"] is not True
    ):
        raise ValueError("WOLF_RELEASE_METADATA_VALUES_INVALID")

    for row in meta["files"]:
        p = release_dir / row["filename"]
        if not p.is_file() or p.stat().st_size != row["sizeBytes"] or digest(p) != row["sha256"]:
            raise ValueError(f"WOLF_RELEASE_ASSET_HASH_MISMATCH: {row['filename']}")

    # Validate distribution archive closure (`build.json`, browser files, support files, source archive)
    expected_dist = set((*BROWSER_FILES, *SUPPORT_FILES))
    with tarfile.open(release_dir / "wolf-web.tar.gz", "r:gz") as tar:
        names = tar.getnames()
        if len(names) != len(set(names)) or set(names) != expected_dist | {"build.json"}:
            raise ValueError("WOLF_DISTRIBUTION_ARCHIVE_ENTRIES_INVALID")
        manifest = json.load(tar.extractfile("build.json"))
        if manifest.get("format") != ADAPTER_ABI or len(manifest.get("files", [])) != len(expected_dist):
            raise ValueError("WOLF_DISTRIBUTION_BUILD_JSON_INVALID")
        for entry in manifest["files"]:
            payload = tar.extractfile(entry["path"]).read()
            if len(payload) != entry["size"] or hashlib.sha256(payload).hexdigest() != entry["sha256"]:
                raise ValueError(f"WOLF_DISTRIBUTION_ENTRY_HASH_MISMATCH: {entry['path']}")
        for bundled_js, allow_exports, allow_runtime_import in (
            ("wolf.mjs", True, False),
            ("wolf-worker.mjs", False, True),
        ):
            js_text = tar.extractfile(bundled_js).read().decode("utf-8")
            assert_no_forbidden_bundle_imports(
                js_text,
                bundled_js,
                allow_exports=allow_exports,
                allow_annotated_runtime_import=allow_runtime_import,
            )
        src_bytes = tar.extractfile("wolf-source.tar.gz").read()

    import io

    with tarfile.open(fileobj=io.BytesIO(src_bytes), mode="r:gz") as src_tar:
        src_names = src_tar.getnames()
        if len(src_names) != len(set(src_names)) or any(
            not n.startswith("wolf-web/") or ".." in Path(n).parts for n in src_names
        ):
            raise ValueError("WOLF_SOURCE_ARCHIVE_INVALID")
        src_id = json.load(src_tar.extractfile("wolf-web/.retrom-source.json"))
        rows_hash = hashlib.sha256(
            json.dumps(src_id["rows"], sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
        ).hexdigest()
        if src_id["commit"] != meta["commit"] or rows_hash != meta["sourceTreeSha256"]:
            raise ValueError("WOLF_SOURCE_ARCHIVE_IDENTITY_MISMATCH")
        src_name_set = set(src_names)
        for req in (
            "Cargo.toml",
            "Cargo.lock",
            "LICENSE",
            "RETROM.md",
            "retrom-fork.json",
            "platform/web/wolf.mjs",
            "platform/web/wolf-worker.mjs",
            "scripts/build_retrom_candidate.py",
        ):
            if "wolf-web/" + req not in src_name_set:
                raise ValueError(f"WOLF_SOURCE_ARCHIVE_MISSING_INPUT: {req}")
        for entry_rel in ("platform/web/wolf.mjs", "platform/web/wolf-worker.mjs"):
            entry_text = src_tar.extractfile("wolf-web/" + entry_rel).read().decode("utf-8")
            for helper_rel in find_esm_helper_imports(entry_text):
                expected = "wolf-web/platform/web/" + helper_rel.removeprefix("./")
                if expected not in src_name_set:
                    raise ValueError(f"WOLF_SOURCE_ARCHIVE_MISSING_HELPER: {entry_rel} -> {helper_rel}")

    return meta


def main() -> None:
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--check-tag":
        print(json.dumps(parse_tag(args[1])))
        return
    if len(args) == 2 and args[0] == "--verify":
        meta = verify_release_dir(Path(args[1]).resolve())
        print(json.dumps({"verified": True, "tag": meta["tag"], "commit": meta["commit"], "files": meta["files"]}, indent=2))
        return

    allow_dirty = False
    if "--allow-dirty" in args:
        allow_dirty = True
        args = [a for a in args if a != "--allow-dirty"]

    opts: dict[str, str] = {}
    i = 0
    while i < len(args):
        if args[i] in ("--first", "--second", "--tag", "--output") and i + 1 < len(args):
            opts[args[i]] = args[i + 1]
            i += 2
        else:
            raise SystemExit(
                "Usage: build_retrom_release.py --first <dir1> --second <dir2> --tag <vX.Y.Z> --output <empty-dir> [--allow-dirty]"
            )
    if set(opts.keys()) != {"--first", "--second", "--tag", "--output"}:
        raise SystemExit("Missing required flags: --first --second --tag --output")

    first = Path(opts["--first"])
    second = Path(opts["--second"])
    output = Path(opts["--output"])
    if not (first.is_absolute() and second.is_absolute() and output.is_absolute()):
        raise ValueError("WOLF_ABSOLUTE_PATHS_REQUIRED")
    if output.exists() and (not output.is_dir() or any(output.iterdir())):
        raise ValueError("WOLF_EMPTY_RELEASE_OUTPUT_REQUIRED")
    output.mkdir(parents=True, exist_ok=True)

    tag_info = parse_tag(opts["--tag"])
    identity = verify_candidate_pair(first, second, allow_dirty=allow_dirty)

    list1 = tar_listing(first / "wolf-web.tar.gz")
    list2 = tar_listing(second / "wolf-web.tar.gz")
    if list1 != list2:
        raise ValueError("WOLF_TAR_LISTING_MISMATCH")

    if (first / "wolf-web-LICENSE.txt").read_bytes() != (ROOT / "LICENSE").read_bytes():
        raise ValueError("WOLF_LICENSE_MISMATCH")

    for row in identity["files"]:
        shutil.copyfile(first / row["filename"], output / row["filename"])

    metadata = {
        "schemaVersion": 1,
        "kind": "RETROM_CORE_RELEASE_V1",
        "tag": tag_info["tag"],
        "version": tag_info["version"],
        "prerelease": tag_info["prerelease"],
        "repository": identity["repository"],
        "coreId": identity["coreId"],
        "commit": identity["commit"],
        "sourceTreeSha256": identity["sourceTreeSha256"],
        "adapterAbi": identity["adapterAbi"],
        "license": "MPL-2.0",
        "sourceUrl": f"{identity['repository']}/tree/{identity['commit']}",
        "files": identity["files"],
        "reproducibility": {
            "completeBuilds": 2,
            "wholeArchiveAndLicenseIdentical": True,
            "tarListingSha256": hashlib.sha256(list1.encode("utf-8")).hexdigest(),
        },
    }
    (output / "wolf-web-release.json").write_text(
        json.dumps(metadata, sort_keys=True, indent=2, ensure_ascii=False) + "\n",
        encoding="utf-8",
        newline="\n",
    )
    verify_release_dir(output)
    print(json.dumps(metadata, indent=2))


if __name__ == "__main__":
    main()
