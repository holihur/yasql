#!/usr/bin/env bash
# Repository policy checks: no Rust unsafe, dependency whitelist, provenance
# consistency, no tracked pycache, and generated docs freshness.
set -euo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

echo "== repository policy checks =="

bad=$(grep -rnE '\bunsafe\b' src tests --include='*.rs' | grep -vE '^[^:]+:[0-9]+:[[:space:]]*//' || true)
if [ -n "$bad" ]; then
  echo "FAIL: Rust unsafe code is not allowed:" >&2
  echo "$bad" >&2
  exit 1
fi
echo "  ok   no Rust unsafe code"

python3 - <<'PY'
import re, pathlib
text = pathlib.Path('Cargo.toml').read_text(encoding='utf-8')
section = None
deps = []
for raw in text.splitlines():
    line = raw.strip()
    if line.startswith('[') and line.endswith(']'):
        section = line
        continue
    if section in ('[dependencies]', '[dev-dependencies]', '[build-dependencies]') and line and not line.startswith('#'):
        name = line.split('=', 1)[0].strip().strip('"')
        if name:
            deps.append(name)
allowed = {'rustls', 'rustls-pemfile', 'serde', 'serde_json', 'libc'}
extra = sorted(set(deps) - allowed)
if extra:
    raise SystemExit(f'FAIL: dependencies outside whitelist: {extra}')
print(f'  ok   dependency whitelist ({", ".join(sorted(set(deps)))})')
PY

python3 - <<'PY'
import json, pathlib
root = pathlib.Path('.')
expected = json.loads((root / 'tests/go_mysql_server/inventory.json').read_text(encoding='utf-8'))['upstream']['commit']
wrong = 'd483d117d2d7e7624c86f3d21afd2b1617d21221'
files = [
    'README.md', 'README.en.md', 'CHANGELOG.md', 'docs/testing.md',
    'docs/architecture.md', 'tests/go_mysql_server/README.md',
    'tests/go_mysql_server/extract.py', 'tests/go_mysql_server/inventory.json',
]
for rel in files:
    p = root / rel
    if not p.exists():
        raise SystemExit(f'FAIL: missing required file {rel}')
    text = p.read_text(encoding='utf-8')
    if wrong in text:
        raise SystemExit(f'FAIL: stale upstream commit hash in {rel}')
    if rel in ('README.md', 'README.en.md', 'CHANGELOG.md', 'docs/testing.md', 'docs/architecture.md', 'tests/go_mysql_server/README.md', 'tests/go_mysql_server/extract.py', 'tests/go_mysql_server/inventory.json') and expected not in text:
        raise SystemExit(f'FAIL: upstream commit hash missing in {rel}')
print(f'  ok   upstream provenance hash consistent ({expected})')
PY

if git ls-files | grep -qE '(^|/)__pycache__/|\.pyc$'; then
  echo "FAIL: Python bytecode caches are tracked" >&2
  exit 1
fi
echo "  ok   no tracked Python bytecode"

python3 scripts/generate_compat.py --check
test -f NOTICE
test -f THIRD_PARTY_LICENSES.md
echo "  ok   release/legal docs present"
echo "PASS: repository policy checks"
