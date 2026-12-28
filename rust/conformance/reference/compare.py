"""Compares two recordings made by record.mjs, probe by probe.

    python3 compare.py captures/original.json captures/rust.json

Values that differ on every run (trace ids, expiry times, tickets) are ignored.
Exits non-zero when a probe named in --require differs or is missing.
"""
import json
import sys

VOLATILE = {"traceId", "expiresAt", "ticket", "serverTime"}


def normalize(value):
    if isinstance(value, dict):
        return {k: "<volatile>" if k in VOLATILE else normalize(v) for k, v in value.items()}
    if isinstance(value, list):
        return [normalize(v) for v in value]
    return value


def key(probe):
    if "status" in probe:
        headers = probe["headers"]
        return [probe["status"], headers.get("content-type"), headers.get("cache-control"), normalize(probe["body"])]
    return normalize(probe["transcript"])


def load(path):
    return {probe["name"]: probe for probe in json.load(open(path))["probes"]}


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--require=")]
    required = [a.split("=", 1)[1] for a in sys.argv[1:] if a.startswith("--require=")]
    reference, candidate = load(args[0]), load(args[1])
    different = []
    for name, probe in reference.items():
        other = candidate.get(name)
        same = other is not None and json.dumps(key(probe)) == json.dumps(key(other))
        print(f"{'same     ' if same else 'DIFFERENT'} {name}")
        if not same:
            different.append(name)
    print(f"{len(reference) - len(different)} same, {len(different)} different")
    failed = [name for name in different if any(name.startswith(prefix) for prefix in required)]
    sys.exit(1 if failed else 0)


main()
