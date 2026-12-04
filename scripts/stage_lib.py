#!/usr/bin/env python3
"""Copy the release shared library next to the bindings (cross-platform).

Used by build-all.sh and the CI workflow, where shell globbing is awkward.
"""

import shutil
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
NAMES = {
    "win32": ["irisp_embed.dll", "irisp_embed.dll.lib"],
    "darwin": ["libirisp_embed.dylib"],
}
TARGETS = [
    ROOT / "bindings" / "python" / "irisp_embed" / "lib",
    ROOT / "dist" / "cpp" / "lib",
]


def main():
    profile = sys.argv[1] if len(sys.argv) > 1 else "release"
    names = NAMES.get(sys.platform, ["libirisp_embed.so"])
    source_dir = ROOT / "target" / profile
    copied = []
    for name in names:
        source = source_dir / name
        if not source.is_file():
            continue
        for target in TARGETS:
            target.mkdir(parents=True, exist_ok=True)
            shutil.copy2(source, target / name)
        copied.append(name)
    if not copied:
        print(f"no shared library found in {source_dir} for platform {sys.platform}", file=sys.stderr)
        return 1
    print("staged: " + ", ".join(copied))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
