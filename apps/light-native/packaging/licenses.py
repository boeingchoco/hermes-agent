"""Write the licence texts of everything inside the exe into one folder: licenses.py OUT_DIR"""

import json
import pathlib
import shutil
import subprocess
import sys

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent
TARGET = "x86_64-pc-windows-gnullvm"
NAMES = ("license", "licence", "copying", "notice", "unlicense", "copyright")


def shipped(meta):
    """Package ids linked into the app: normal dependencies only, walked from the app crate."""
    nodes = {node["id"]: node for node in meta["resolve"]["nodes"]}
    todo = [p["id"] for p in meta["packages"] if p["name"] == "hermes-light"]
    seen = set()
    while todo:
        current = todo.pop()
        if current in seen:
            continue
        seen.add(current)
        for dep in nodes[current]["deps"]:
            if any(kind["kind"] is None for kind in dep["dep_kinds"]):
                todo.append(dep["pkg"])
    return seen


def texts(package):
    folder = pathlib.Path(package["manifest_path"]).parent
    found = [p for p in sorted(folder.iterdir()) if p.is_file() and p.name.lower().startswith(NAMES)]
    if not found and package.get("license_file"):
        found = [folder / package["license_file"]]
    return [p.read_text(encoding="utf-8", errors="replace").strip() for p in found if p.is_file()]


def main():
    out = pathlib.Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    command = ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", TARGET]
    # The first run may download every package.
    run = subprocess.run(command, cwd=ROOT, check=True, capture_output=True, text=True, timeout=900)
    meta = json.loads(run.stdout)
    linked = shipped(meta)
    own = set(meta["workspace_members"])
    bodies = {}
    listing, bare = [], []
    for package in sorted(meta["packages"], key=lambda p: (p["name"], p["version"])):
        if package["id"] not in linked or package["id"] in own:
            continue
        label = f"{package['name']} {package['version']}"
        listing.append(f"{label}  ({package['license'] or 'see text'})  {package['repository'] or ''}".rstrip())
        found = texts(package)
        if not found:
            bare.append(label)
        for body in found:
            bodies.setdefault(body, []).append(label)
    rule = "\n" + "=" * 78 + "\n"
    parts = ["Rust packages inside Hermes Light Native\n\n" + "\n".join(listing)]
    if bare:
        parts.append("These packages ship no licence file; the licence named above applies:\n\n" + "\n".join(bare))
    parts += [", ".join(users) + "\n\n" + body for body, users in bodies.items()]
    (out / "THIRD-PARTY.txt").write_text(rule.join(parts) + "\n", encoding="utf-8")
    shutil.copy(ROOT.parent.parent / "LICENSE", out / "LICENSE.txt")
    for font in sorted((ROOT / "assets" / "fonts").glob("*.txt")):
        shutil.copy(font, out / font.name)
    print(f"{len(listing)} packages, {len(bodies)} licence texts, {len(bare)} without a file")


if __name__ == "__main__":
    main()
