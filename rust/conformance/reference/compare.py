"""Compares two recordings made by record.mjs, probe by probe.

    python3 compare.py captures/original.json captures/rust.json

Values that differ on every run (trace ids, expiry times, tickets) are ignored. An icon's signed address holds its expiry,
so record both servers within the same half hour.
--verbose prints each differing field. Exits non-zero when a probe named in --require differs or is missing.
"""
import json
import sys

VOLATILE = {"traceId", "expiresAt", "ticket", "serverTime", "readAt", "managerId", "at", "lastConnectedAt"}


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
    return normalize(probe["transcript"])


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
    reference, candidate = load(args[0]), load(args[1])
    different = []
    for name, probe in reference.items():
        other = candidate.get(name)
        same = other is not None and json.dumps(key(probe)) == json.dumps(key(other))
        print(f"{'same     ' if same else 'DIFFERENT'} {name}")
        if not same:
            different.append(name)
            if verbose and other is not None:
                for path, left, right in differences(key(probe), key(other)):
                    print(f"    {path}: {json.dumps(left)[:160]} | {json.dumps(right)[:160]}")
    print(f"{len(reference) - len(different)} same, {len(different)} different")
    failed = [name for name in different if any(name.startswith(prefix) for prefix in required)]
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
