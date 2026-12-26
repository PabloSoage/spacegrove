"""Compares two exports (SpaceGrove or WizTree) item by item.

    python tools/compare_csv.py wiztree.csv spacegrove.csv [examples]

Files that changed between both scans show up too: compare something quiet, or scan twice.
"""

import csv
import sys
from collections import Counter


def load(path):
    out = {}
    with open(path, encoding="utf-8-sig", newline="") as f:
        for r in csv.reader(f):
            if len(r) >= 7 and r[1].isdigit():
                link = len(r[2]) > 1 and r[2].startswith("0")
                out[r[0]] = (int(r[1]), int(r[2]), r[3], int(r[4]), int(r[5]), int(r[6]), link)
    return out


def main():
    a, b = load(sys.argv[1]), load(sys.argv[2])
    show = int(sys.argv[3]) if len(sys.argv) > 3 else 5
    folder = lambda p: p.endswith(("\\", "/"))
    only_a, only_b = a.keys() - b.keys(), b.keys() - a.keys()
    print(f"items: {len(a)} and {len(b)}; only in the first {len(only_a)}, in the second {len(only_b)}")
    for name, only in (("first", only_a), ("second", only_b)):
        for p in sorted(only)[:show]:
            print(f"  only in the {name}: {p}")
    names = ["size", "allocated", "modified", "attributes", "files", "folders", "hard link"]
    count, delta, examples = Counter(), Counter(), {}
    for p in a.keys() & b.keys():
        for k, (x, y) in enumerate(zip(a[p], b[p])):
            if x != y:
                key = ("folder " if folder(p) else "file ") + names[k]
                count[key] += 1
                if k < 2:
                    delta[key] += y - x
                examples.setdefault(key, []).append((p, x, y))
    for key, n in sorted(count.items()):
        extra = f", second - first = {delta[key]}" if key in delta else ""
        print(f"{key}: {n} differ{extra}")
        for p, x, y in sorted(examples[key])[:show]:
            print(f"  {x} | {y}  {p}")


if __name__ == "__main__":
    main()
