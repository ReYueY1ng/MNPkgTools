#!/usr/bin/env python3
"""Generate an mnpkgtools.manifest.json for a plain directory.

Use this when you want to build a *new* .pkg from your own files instead of
repacking an archive that was unpacked with `mnpkgtools extract --raw`.

    python3 scripts/make_manifest.py <src_dir> [manifest_path] [layout] [field0] [version]

Defaults: manifest_path = <src_dir>/mnpkgtools.manifest.json, layout = legacy,
field0 = 160086, version = 9 (the values `game_script.pkg` carries).

Entry order is the sorted file list; every file is recorded as `raw`, which is
what `mnpkgtools pack` requires. An existing mnpkgtools.manifest.json inside
<src_dir> is skipped, so it is safe to keep the manifest next to the payload
(the GUI needs it there). Empty directories cannot be represented in a .pkg.

File names that the extractor would have to rewrite (traversal, drive letters,
control characters, Windows device names) are refused here, because `pack`
validates manifest paths with the same rules.
"""
import json
import os
import sys

RESERVED = {"CON", "PRN", "AUX", "NUL"} | {f"COM{i}" for i in range(1, 10)} | {
    f"LPT{i}" for i in range(1, 10)
}


def unsafe_reason(rel):
    for part in rel.split("/"):
        if part in ("", ".", ".."):
            return "unsafe path component"
        if ":" in part:
            return "':' in component"
        if any(ord(c) < 32 for c in part):
            return "control character in component"
        if part.split(".")[0].upper() in RESERVED:
            return "Windows reserved device name"
        if len(part.encode()) > 255:
            return "component longer than 255 bytes"
    return None


def main():
    if len(sys.argv) < 2:
        print(__doc__.strip())
        return 2
    src = sys.argv[1]
    out = sys.argv[2] if len(sys.argv) > 2 else os.path.join(src, "mnpkgtools.manifest.json")
    layout = sys.argv[3] if len(sys.argv) > 3 else "legacy"
    field0 = int(sys.argv[4]) if len(sys.argv) > 4 else 160086
    version = int(sys.argv[5]) if len(sys.argv) > 5 else 9

    names = []
    for root, dirs, files in os.walk(src):
        dirs.sort()
        for f in sorted(files):
            if f == "mnpkgtools.manifest.json":
                continue
            names.append(os.path.relpath(os.path.join(root, f), src).replace(os.sep, "/"))
    names.sort()

    bad = [(n, unsafe_reason(n)) for n in names if unsafe_reason(n)]
    if bad:
        print("refusing to write a manifest: pack would reject these names:")
        for n, why in bad:
            print(f"  {n}: {why}")
        print("rename them (see docs/re/topics/MNPkgTools_pkg_toolkit.md §4) and re-run.")
        return 1
    if not names:
        print(f"no files under {src}")
        return 1

    entries = []
    for i, n in enumerate(names):
        size = os.path.getsize(os.path.join(src, n))
        entries.append({
            "index": i,
            "name": n,
            "size": size,
            "archive_size": size,
            "path": n,
            "stored": "raw",
            "rewritten": False,
            "notes": [],
            "idx": {},
            "compressed": False,
        })

    manifest = {
        "tool": "MNPkgTools",
        "tool_version": "0.2.0",
        "format": 1,
        "source": {
            "path": os.path.basename(out),
            "file_size": 0,
            "field0": field0,
            "version": version,
            "index_offset": 0,
            "index_size": 0,
            "layout": layout,
            "entry_count": len(entries),
            "block_count": 0,
        },
        "extract": {
            "raw": True,
            "decode_textures": False,
            "images_only": False,
            "path_mode": "safe",
        },
        "entries": entries,
    }
    with open(out, "w") as fh:
        json.dump(manifest, fh, indent=1)
    print(f"wrote {out}: {len(entries)} entries, layout={layout}, field0={field0}, version={version}")
    print(f"now run: mnpkgtools pack {src} --output NEW.pkg --verify")
    return 0


if __name__ == "__main__":
    sys.exit(main())
