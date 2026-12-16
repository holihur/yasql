#!/usr/bin/env python3
"""Generate a minimal CycloneDX-compatible SBOM from Cargo.lock.

Usage: python3 scripts/generate_sbom.py [OUTPUT] [--check]
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def parse_lock() -> list[tuple[str, str]]:
    packages: list[tuple[str, str]] = []
    name = version = None
    for line in (ROOT / "Cargo.lock").read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line == "[[package]]":
            if name and version:
                packages.append((name, version))
            name = version = None
        elif line.startswith("name = "):
            name = line.split("=", 1)[1].strip().strip('"')
        elif line.startswith("version = "):
            version = line.split("=", 1)[1].strip().strip('"')
    if name and version:
        packages.append((name, version))
    return packages


def project_meta() -> tuple[str, str]:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    name = re.search(r'(?m)^name\s*=\s*"([^"]+)"', text)
    version = re.search(r'(?m)^version\s*=\s*"([^"]+)"', text)
    return (name.group(1) if name else "yasql", version.group(1) if version else "0.0.0")


def render() -> dict:
    pname, pver = project_meta()
    components = []
    for name, version in sorted(parse_lock()):
        if name == pname:
            continue
        components.append(
            {
                "type": "library",
                "name": name,
                "version": version,
                "purl": f"pkg:cargo/{name}@{version}",
                "properties": [{"name": "source", "value": "Cargo.lock"}],
            }
        )
    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "name": pname,
                "version": pver,
                "licenses": [{"license": {"id": "MIT"}}],
            },
            "tools": [{"name": "scripts/generate_sbom.py"}],
        },
        "components": components,
    }


def main() -> int:
    args = [a for a in sys.argv[1:] if a != "--check"]
    out = Path(args[0]) if args else ROOT / "dist/sbom.cdx.json"
    rendered = render()
    if "--check" in sys.argv[1:]:
        current = json.loads(out.read_text(encoding="utf-8")) if out.exists() else None
        if current != rendered:
            print(f"{out} is stale; regenerate with scripts/generate_sbom.py", file=sys.stderr)
            return 1
        print(f"{out} is up to date")
        return 0
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(rendered, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"wrote {out} ({len(rendered['components'])} components)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
