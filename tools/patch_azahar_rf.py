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
    # Some upstream patterns contain the replacement token itself (for
    # example, a platform condition simplified to one of its subexpressions).
    # Conversely, some compatibility declarations contain the old text.
    # Treat the latter as already patched only when the complete replacement
    # contains the upstream text; otherwise patch the remaining old pattern.
    if old_count == 1 and not (old in new and new_count == 1):
        path.write_text(text.replace(old, new, 1), encoding="utf-8")
        print(f"patched: {description}")
        return
    if old_count == 0 or (old in new and old_count == 1 and new_count == 1):
        if new_count > 0:
            print(f"already patched: {description}")
            return
    raise SystemExit(
        f"cannot apply {description}: expected one old match or one patched match, "
        f"found old={old_count}, patched={new_count} in {path}"
    )



def patch_draw_site_lambda(root: pathlib.Path) -> None:
    """Avoid MSVC C4456: a DrawSite lambda shadows the enclosing GpuCall lambda."""
    path = root / "src/common/hitch_tracker.cpp"
    content = path.read_text(encoding="utf-8")
    old = "const auto of = [&](DrawSite what) { return sites[static_cast<std::size_t>(what)]; };"
    new = "const auto site_value = [&](DrawSite what) { return sites[static_cast<std::size_t>(what)]; };"
    old_count = content.count(old)
    new_count = content.count(new)

    if old_count == 1 and new_count == 0:
        start = content.index(old)
        marker = "        Detail::CommandListWords& list_words = Detail::ListWords();"
        end = content.find(marker, start)
        if end < 0:
            raise SystemExit("cannot locate end of DrawSite lambda scope in " + str(path))
        block = content[start:end]
        block = block.replace(old, new, 1)
        patched = re.sub(r"\bof(?=\s*\()", "site_value", block)
        if patched == block or "site_value(DrawSite::Draws)" not in patched:
            raise SystemExit("could not safely rename DrawSite lambda uses in " + str(path))
        content = content[:start] + patched + content[end:]
        path.write_text(content, encoding="utf-8")
        print("patched: avoid MSVC DrawSite lambda shadowing warning")
        return

    if old_count == 0 and new_count == 1:
        start = content.index(new)
        marker = "        Detail::CommandListWords& list_words = Detail::ListWords();"
        end = content.find(marker, start)
        if end < 0 or re.search(r"\bof\s*\(", content[start:end]):
            raise SystemExit("DrawSite lambda patch is incomplete in " + str(path))
        print("already patched: avoid MSVC DrawSite lambda shadowing warning")
        return

    raise SystemExit(
        "cannot patch DrawSite lambda shadowing: expected one upstream or patched declaration, "
        f"found upstream={old_count}, patched={new_count} in {path}"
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

    replace_exact(
        root / "src/input_common/main.cpp",
        "const auto native_button{static_cast<Settings::NativeButton::Values>(button)};",
        "[[maybe_unused]] const auto native_button{static_cast<Settings::NativeButton::Values>(button)};",
        "optional native controller button mapping in Libretro builds",
    )
    replace_exact(
        root / "src/input_common/main.cpp",
        "const auto native_analog{static_cast<Settings::NativeAnalog::Values>(analog)};",
        "[[maybe_unused]] const auto native_analog{static_cast<Settings::NativeAnalog::Values>(analog)};",
        "optional native controller analog mapping in Libretro builds",
    )

    # MSVC C5038: constructor initializer order must follow member declaration order.
    # list_repeat is declared before memory/debug_context and the PICA pipeline engines.
    replace_exact(
        root / "src/video_core/pica/pica_core.cpp",
        "    : memory{memory_}, debug_context{std::move(debug_context_)},\n      geometry_pipeline{regs.internal, gs_unit, gs_setup},\n      shader_engine{CreateEngine(Settings::values.use_shader_jit.GetValue())},\n      few_vertices_engine{CreateEngine(false)}, list_repeat{std::make_unique<ListRepeat>()} {",
        "    : list_repeat{std::make_unique<ListRepeat>()}, memory{memory_},\n      debug_context{std::move(debug_context_)},\n      geometry_pipeline{regs.internal, gs_unit, gs_setup},\n      shader_engine{CreateEngine(Settings::values.use_shader_jit.GetValue())},\n      few_vertices_engine{CreateEngine(false)} {",
        "PicaCore member initialization order (MSVC C5038)",
    )

    patch_draw_site_lambda(root)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
