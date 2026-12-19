#!/usr/bin/env python3
"""Extract compact Redis 8.0 command metadata checklist (facts only, no docs).

Usage: python3 scripts/extract_redis_commands.py /path/to/redis-8.0.0 > tests/redis/commands_8.0.tsv
"""
import json
import pathlib
import sys


def clean(value):
    return " ".join(str(value).replace("\t", " ").replace("\r", " ").replace("\n", " ").split())


def key_span(entry):
    specs = entry.get("key_specs") or []
    firsts, lasts, steps = [], [], []
    for spec in specs:
        bs = spec.get("begin_search") or {}
        idx = bs.get("index")
        if not isinstance(idx, dict) or "pos" not in idx:
            continue
        pos = int(idx["pos"])
        fk = spec.get("find_keys") or {}
        if isinstance(fk.get("range"), dict):
            r = fk["range"]
            firsts.append(pos)
            lasts.append(pos + int(r.get("lastkey", 0)))
            steps.append(int(r.get("step", 1)))
        elif isinstance(fk.get("keynum"), dict):
            k = fk["keynum"]
            firsts.append(pos)
            lasts.append(-1)
            steps.append(int(k.get("step", 1)))
    if not firsts:
        return 0, 0, 0
    return min(firsts), max(lasts), steps[0]


def acl_categories(entry):
    cats = [str(c).lower() for c in entry.get("acl_categories") or []]
    flags = {str(f).lower() for f in entry.get("command_flags") or []}
    if "readonly" in flags and "read" not in cats:
        cats.append("read")
    if "write" in flags and "write" not in cats:
        cats.append("write")
    if "fast" in flags and "fast" not in cats:
        cats.append("fast")
    return ",".join("@" + c for c in cats)


def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: extract_redis_commands.py REDIS_8_SRC")
    src = pathlib.Path(sys.argv[1])
    files = sorted((src / "src" / "commands").glob("*.json"))
    if not files:
        raise SystemExit(f"no command JSON found under {src}/src/commands")
    rows = []
    for path in files:
        data = json.loads(path.read_text(encoding="utf-8"))
        for key, entry in data.items():
            container = entry.get("container")
            full = f"{container}|{key}" if container else key
            arity = int(entry.get("arity", 0))
            flags = ",".join(str(f).lower() for f in entry.get("command_flags") or [])
            group = entry.get("group") or ""
            acl = acl_categories(entry)
            first, last, step = key_span(entry)
            summary = clean(entry.get("summary") or "")
            since = clean(entry.get("since") or "")
            complexity = clean(entry.get("complexity") or "")
            rows.append((full, arity, flags, group, acl, first, last, step, summary, since, complexity))
    rows.sort(key=lambda r: r[0])
    print("# Redis 8.0.0 command metadata checklist generated from redis/redis tag 8.0.0 (commit e91a340e241cf0abe3c6a0c254214fbe4aa1d95f); facts only.")
    print("# columns: name\\tarity\\tflags\\tgroup\\tacl\\tfirst_key\\tlast_key\\tstep\\tsummary\\tsince\\tcomplexity")
    for row in rows:
        print("\t".join(str(x) for x in row).rstrip("\t"))


if __name__ == "__main__":
    main()
