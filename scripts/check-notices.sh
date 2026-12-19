#!/bin/sh
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
python3 - <<'PY'
from collections import Counter
from pathlib import Path
import re
import sys

notices = Path('THIRD_PARTY_NOTICES.md').read_text(encoding='utf-8')
match = re.search(r'^### Adapted files\s*\n(.*?)(?=^### |^## |\Z)', notices, re.M | re.S)
if not match:
    sys.exit('missing adapted-files table')
rows = re.findall(r'^\|\s*`(src/[^`]+)`\s*\|\s*rust-anything\s+`([^`]+)`\s*\|', match.group(1), re.M)
if not rows:
    sys.exit('empty adapted-files table')
listed = Counter(rows)
headers = Counter()
errors = []
comment = re.compile(r'^\s*(?://+|/\*+|\*|#|<!--|--)\s*(.*?)\s*(?:\*/|-->)?\s*$')
markers = re.compile(r'Apache|SPDX|Anthropic|Copyright', re.I)
adapted = re.compile(r'Adapted from rust-anything\s+(src/\S+)\s+\(MIT, Copyright \(c\) 2026 Erkam Yaman\)\. See THIRD_PARTY_NOTICES\.md\.', re.I)
for folder in ('src', 'templates', 'examples', 'skills'):
    for path in Path(folder).rglob('*'):
        if not path.is_file():
            continue
        for number, line in enumerate(path.read_text(encoding='utf-8').splitlines(), 1):
            item = comment.match(line)
            if not item:
                continue
            content = item.group(1)
            header = adapted.fullmatch(content)
            if 'adapted from' in content.lower():
                if folder != 'src' or not header:
                    errors.append(f'{path}:{number}: unrecognized adapted header')
                else:
                    headers[(path.as_posix(), header.group(1))] += 1
            if markers.search(content) and not header:
                errors.append(f'{path}:{number}: unlisted attribution header')
if headers != listed:
    errors.append(f'adapted headers and notice rows differ: headers={dict(headers)}, rows={dict(listed)}')
if any(count != 1 for count in listed.values()) or any(count != 1 for count in headers.values()):
    errors.append('adapted headers and notice rows must each occur once')
if errors:
    sys.exit('\n'.join(errors))
PY
package_list=$(cargo package --list --allow-dirty)
for required in LICENSE LICENSES/Apache-2.0.txt THIRD_PARTY_NOTICES.md; do
    if ! printf '%s\n' "$package_list" | grep -Fx "$required" >/dev/null; then
        printf 'missing package file: %s\n' "$required" >&2
        exit 1
    fi
done
if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
    history=$(git log --format=%B)
    if printf '%s\n' "$history" | grep -iE 'co-authored-by|generated with|noreply@anthropic' >/dev/null; then
        printf '%s\n' 'disallowed attribution in git history' >&2
        exit 1
    fi
else
    printf '%s\n' 'Not a git repository; skipping history check.'
fi
printf '%s\n' 'Notice checks passed.'
