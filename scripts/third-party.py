#!/usr/bin/env python3
"""Prints the licenses of every crate built into kroak, for the release archives."""
import json, pathlib, subprocess, sys

target = sys.argv[1]
meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", target]))
packages = {p["id"]: p for p in meta["packages"]}
nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
root = meta["resolve"]["root"]
seen, todo = set(), [root]
while todo:
    crate = todo.pop()
    if crate in seen:
        continue
    seen.add(crate)
    for dep in nodes[crate]["deps"]:
        if any(kind["kind"] is None for kind in dep["dep_kinds"]):
            todo.append(dep["pkg"])

print("kroak includes the following software.")
for p in sorted((packages[i] for i in seen - {root}), key=lambda p: (p["name"], p["version"])):
    print(f"\n{'=' * 78}\n{p['name']} {p['version']}: {p['license'] or 'see below'}")
    print(p["repository"] or f"https://crates.io/crates/{p['name']}")
    folder = pathlib.Path(p["manifest_path"]).parent
    for f in sorted(folder.iterdir()):
        if f.is_file() and f.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE", "COPYRIGHT", "UNLICENSE")):
            print(f"\n--- {f.name}\n{f.read_text(errors='replace').strip()}")
