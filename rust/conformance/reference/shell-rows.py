#!/usr/bin/env python3
"""Compares the shells shell-rows.mjs expects with what a server on that copy answers.

usage: REFERENCE_TOKEN=... shell-rows.py <base-url> <expected.json>
Exits non-zero when any field differs.
"""

import json
import os
import re
import sys
import urllib.request

from compare import differences

base, expected_file = sys.argv[1:3]
expected = json.load(open(expected_file))
QUERIES = {"full": "", "trimmed": "?omitIdleSubagents=1&omitOlderSettled=1"}
found = {}
for name, query in QUERIES.items():
    request = urllib.request.Request(
        f"{base}/api/orchestration/shell{query}",
        headers={
            "authorization": f"Bearer {os.environ['REFERENCE_TOKEN'].strip()}",
            "x-t3-orchestration-protocol": "2",
        },
    )
    actual = json.load(urllib.request.urlopen(request))
    wanted = expected[name]
    for snapshot in (wanted, actual):
        # One follows the clock; the other is the event sequence, which the generator does not move.
        for moving in ("before", "asOfSequence"):
            (snapshot.get("olderSettled") or {}).pop(moving, None)
    checked = 0
    for part in ("threads", "olderSettled"):
        checked += len(json.dumps(wanted.get(part)))
        for path, left, right in differences(wanted.get(part), actual.get(part), part):
            shape = f"{name} {re.sub(r'\[[0-9]+\]', '[]', path)}"
            found.setdefault(shape, []).append((path, left, right))
    print(f"{name}: {len(wanted['threads'])} threads, {checked} bytes compared")
for shape, cases in found.items():
    path, left, right = cases[0]
    print(f"{len(cases)}x {shape}  {path}: {json.dumps(left)[:200]} | {json.dumps(right)[:200]}")
sys.exit(1 if found else 0)
