#!/usr/bin/env python3
"""Apply small, audited build-compatibility patches to the pinned Azahar-RF tree.

The upstream submodule remains pinned and unmodified in Git history. These
patches are applied only in the build working tree and are idempotent.
"""

from __future__ import annotations

import pathlib
import sys


def replace_exact(path: pathlib.Path, old: str, new: str, description: str) -> None:
    text = path.read_text(encoding="utf-8")
    old_count = text.count(old)
    new_count = text.count(new)
    if old_count == 1:
        path.write_text(text.replace(old, new), encoding="utf-8")
        print(f"patched: {description}")
        return
    if old_count == 0 and new_count == 1:
        print(f"already patched: {description}")
        return
    raise SystemExit(
        f"cannot apply {description}: expected one old match or one patched match, "
        f"found old={old_count}, patched={new_count} in {path}"
    )


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {pathlib.Path(sys.argv[0]).name} AZAHAR_RF_SOURCE", file=sys.stderr)
        return 2

    root = pathlib.Path(sys.argv[1]).resolve()
    if not (root / "CMakeLists.txt").is_file():
        print(f"Azahar-RF source tree not found: {root}", file=sys.stderr)
        return 2

    replace_exact(
        root / "src/common/error.cpp",
        "(defined(ANDROID) && !defined(HAVE_LIBRETRO))",
        "defined(ANDROID)",
        "Android strerror_r GNU-signature selection",
    )

    analysis = root / "src/video_core/pica/program_analysis.cpp"
    replacements = (
        (
            "inverted ? 0 : instr.mad.address_register_index",
            "inverted ? 0u : instr.mad.address_register_index.Value()",
            "MAD address-register index conversion (zero branch)",
        ),
        (
            "inverted ? instr.mad.address_register_index : 0",
            "inverted ? instr.mad.address_register_index.Value() : 0u",
            "MAD address-register index conversion (nonzero branch)",
        ),
        (
            "inverted ? 0 : instr.common.address_register_index",
            "inverted ? 0u : instr.common.address_register_index.Value()",
            "common address-register index conversion (zero branch)",
        ),
        (
            "inverted ? instr.common.address_register_index : 0",
            "inverted ? instr.common.address_register_index.Value() : 0u",
            "common address-register index conversion (nonzero branch)",
        ),
    )
    for old, new, description in replacements:
        replace_exact(analysis, old, new, description)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
