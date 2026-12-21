#!/usr/bin/env python3
"""Apply small, audited build-compatibility patches to the pinned Azahar-RF tree.

The upstream submodule remains pinned and unmodified in Git history. These
patches are applied only in the build working tree and are idempotent.
"""

from __future__ import annotations

import pathlib
import re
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

    # Android's libc exports PAGE_SIZE as a macro; it collides with the
    # class member in this header. Rename this implementation-local constant.
    ram_header = root / "src/core/run_ahead_ram.h"
    ram_source = root / "src/core/run_ahead_ram.cpp"
    for path in (ram_header, ram_source):
        content = path.read_text(encoding="utf-8")
        old_count = len(re.findall(r"\bPAGE_SIZE\b", content))
        new_count = len(re.findall(r"\bRUN_AHEAD_PAGE_SIZE\b", content))
        if old_count:
            content = re.sub(r"\bPAGE_SIZE\b", "RUN_AHEAD_PAGE_SIZE", content)
            path.write_text(content, encoding="utf-8")
            print(f"patched run-ahead page-size token: {path}")
        elif new_count == 0:
            raise SystemExit(f"cannot find PAGE_SIZE token in {path}")

    # The standalone Android app can package the separate NCE runner. Aceris's
    # Libretro shared core does not package that helper, so omit NCE host/runner
    # sources when building the Android Libretro library.
    replace_exact(
        root / "src/core/CMakeLists.txt",
        'if (ANDROID AND "arm64" IN_LIST ARCHITECTURE)',
        'if (ANDROID AND "arm64" IN_LIST ARCHITECTURE AND NOT ENABLE_LIBRETRO)',
        "skip standalone NCE runner in Android Libretro builds",
    )

    # NCE is an Android/ARM64-only feature in this build. Keep the optional
    # check behind the same feature macro as its declaration and headers.
    core_cpp = root / "src/core/core.cpp"
    nce_call = "        !Core::NCE::NativeExecutionWanted() &&"
    guarded_nce_call = "#ifdef CITRA_NCE\n" + nce_call + "\n#endif"
    core_text = core_cpp.read_text(encoding="utf-8")
    if guarded_nce_call in core_text:
        print("already patched: guard optional native-code-execution query")
    elif core_text.count(nce_call) == 1:
        core_cpp.write_text(core_text.replace(nce_call, guarded_nce_call), encoding="utf-8")
        print("patched: guard optional native-code-execution query")
    else:
        raise SystemExit(
            "cannot guard NativeExecutionWanted: expected one unguarded call "
            "or one already-guarded call in " + str(core_cpp)
        )

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
