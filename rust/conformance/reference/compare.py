"""Compares two recordings made by record.mjs, probe by probe.

    python3 compare.py captures/original.json captures/rust.json

Values that differ on every run (trace ids, expiry times, tickets) are ignored. An icon's signed address holds its expiry,
so record both servers within the same half hour.
--verbose prints each differing field. --aside=title,idle leaves out what only depends on how fast a server is: when the
title of a new thread is given up, and which idle sessions were let go meanwhile. --aside=abilities leaves out what agents
are said to be able to do, which this server narrows to what it has ported. A shell stream that only put its news
together differently is counted apart when what it says in the end is the same. Exits non-zero when a probe named in --require differs or is missing.
"""
import json
import re
import sys

VOLATILE = {"traceId", "expiresAt", "ticket", "serverTime", "readAt", "managerId", "at", "lastConnectedAt"}


ASIDE = set()
TITLE = {"titleRegeneration", "titleRenamed"}
TITLE_EFFECT = {"thread-title.generate"}


def is_aside(item):
    if not isinstance(item, dict):
        return False
    event = item.get("event", item)
    event = event if isinstance(event, dict) else {}
    about = str(item.get("command_id"))
    if "title" in ASIDE and (about.endswith(":title-complete") or item.get("effect_type") in TITLE_EFFECT):
        return True
    payload = item.get("payload_json") or event.get("payload") or {}
    kind = item.get("event_type") or event.get("type") or ""
    return "idle" in ASIDE and kind == "provider-session.updated" and payload.get("status") == "stopped"


def set_aside(items):
    """The items without what is left out, and without the repeats that leaves. Random ids are numbered anew."""
    kept = []
    for item in items if isinstance(items, list) else []:
        item = strip(item)
        if not is_aside(item) and item not in kept[-1:]:
            kept.append(item)
    kept = kept if isinstance(items, list) else items
    numbers = {}
    renumber = lambda found: numbers.setdefault(found.group(), f"<id #{len(numbers) + 1}>")
    return json.loads(re.sub(r"<id \d+>", renumber, json.dumps(kept)))


def strip(value):
    if isinstance(value, dict):
        told = TITLE if "title" in ASIDE else set()
        told = told | {"capabilities"} if "abilities" in ASIDE else told
        return {k: strip(v) for k, v in value.items() if k not in told}
    return [strip(v) for v in value] if isinstance(value, list) else value


def normalize(value):
    if isinstance(value, dict):
        return {k: "<volatile>" if k in VOLATILE and v is not None else normalize(v) for k, v in value.items()}
    if isinstance(value, list):
        return [normalize(v) for v in value]
    return value


def key(probe):
    if "items" in probe:
        return [normalize(probe["items"]), normalize(probe["exit"])]
    if "status" in probe:
        headers = probe["headers"]
        if probe["name"].startswith("icon served"):
            kept = {name: headers[name] for name in sorted(headers) if name != "connection"}
            return [probe["status"], kept, probe["body"]]
        return [probe["status"], headers.get("content-type"), headers.get("cache-control"), normalize(probe["body"])]
    items = probe["transcript"]
    return normalize(set_aside(items) if ASIDE else items)


def ends(probe):
    """What a shell stream says of each project and thread in the end, or None for another probe."""
    items = probe.get("transcript")
    if not isinstance(items, list) or ": shell" not in probe["name"]:
        return None
    last = {}
    for item in normalize(set_aside(items)):
        kind = item.get("kind") if isinstance(item, dict) else None
        if kind in ("project.updated", "thread.updated"):
            about = item[kind.split(".")[0]]
            last[about["id"]] = about
        elif kind == "thread.patched":
            last[item["threadId"]] = {**last.get(item["threadId"], {}), **item["patch"]}
        elif kind != "snapshot":
            last[kind] = item
    return last


def ends_alike(a, b):
    """One side may tell all of a thread where the other tells only what changed, so what both tell counts."""
    a, b = ends(a), ends(b)
    if a is None or b is None or set(a) != set(b):
        return False
    return all(a[id][field] == b[id][field] for id in a for field in set(a[id]) & set(b[id]))


def differences(a, b, path=""):
    """Where two values differ, as (path, first, second)."""
    if isinstance(a, dict) and isinstance(b, dict):
        if list(a) != list(b) and set(a) == set(b):
            yield path + " key order", list(a), list(b)
        for name in [*a, *(name for name in b if name not in a)]:
            missing = "<absent>"
            yield from differences(a.get(name, missing), b.get(name, missing), f"{path}.{name}")
    elif isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            yield path + " length", len(a), len(b)
        for index, (left, right) in enumerate(zip(a, b)):
            yield from differences(left, right, f"{path}[{index}]")
    elif a != b or type(a) is not type(b):
        yield path, a, b


def load(path):
    return {probe["name"]: probe for probe in json.load(open(path))["probes"]}


def main():
    verbose = "--verbose" in sys.argv
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    required = [a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--require=")]
    ASIDE.update(word for a in sys.argv if a.startswith("--aside=") for word in a[8:].split(","))
    reference, candidate = load(args[0]), load(args[1])
    different, regrouped = [], 0
    for name, probe in reference.items():
        other = candidate.get(name)
        same = other is not None and json.dumps(key(probe)) == json.dumps(key(other))
        if not same and other is not None and "title" in ASIDE and ends_alike(probe, other):
            regrouped += 1
            print(f"regrouped {name}")
            continue
        print(f"{'same     ' if same else 'DIFFERENT'} {name}")
        if not same:
            different.append(name)
            if verbose and other is not None:
                for path, left, right in differences(key(probe), key(other)):
                    print(f"    {path}: {json.dumps(left)[:160]} | {json.dumps(right)[:160]}")
    told = f", {regrouped} regrouped" if regrouped else ""
    print(f"{len(reference) - len(different) - regrouped} same{told}, {len(different)} different")
    failed = [name for name in different if any(name.startswith(prefix) for prefix in required)]
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
