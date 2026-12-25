#!/usr/bin/env python3
"""Exercise Azahar-RF's local compatibility patcher without a full C++ build.

The test creates a tiny fixture tree with the exact upstream source fragments,
runs the patcher twice, and asserts the second pass is byte-for-byte inert.
"""

from __future__ import annotations

import hashlib
import subprocess
import sys
import tempfile
from pathlib import Path


def write(root: Path, relative: str, content: str) -> Path:
    path = root / relative
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    return path


def digest(paths: list[Path]) -> tuple[str, ...]:
    return tuple(hashlib.sha256(path.read_bytes()).hexdigest() for path in paths)


def main() -> int:
    patcher = Path(__file__).with_name("patch_azahar_rf.py")
    if not patcher.is_file():
        raise SystemExit(f"patcher not found: {patcher}")

    with tempfile.TemporaryDirectory(prefix="aceris-azahar-patcher-") as directory:
        root = Path(directory)
        write(root, "CMakeLists.txt", "project(AzaharPatcherFixture)\n")
        error_cpp = write(
            root,
            "src/common/error.cpp",
            "(defined(ANDROID) && !defined(HAVE_LIBRETRO))\n",
        )
        pica_cpp = write(
            root,
            "src/video_core/pica/program_analysis.cpp",
            "\n".join(
                (
                    "inverted ? 0 : instr.mad.address_register_index",
                    "inverted ? instr.mad.address_register_index : 0",
                    "inverted ? 0 : instr.common.address_register_index",
                    "inverted ? instr.common.address_register_index : 0",
                )
            )
            + "\n",
        )
        pica_core_cpp = write(
            root,
            "src/video_core/pica/pica_core.cpp",
            "PicaCore::PicaCore(Memory::MemorySystem& memory_, std::shared_ptr<DebugContext> debug_context_)\n"
            "    : list_repeat{std::make_unique<ListRepeat>()}, memory{memory_},\n"
            "      debug_context{std::move(debug_context_)},\n"
            "      geometry_pipeline{regs.internal, gs_unit, gs_setup},\n"
            "      shader_engine{CreateEngine(Settings::values.use_shader_jit.GetValue())},\n"
            "      few_vertices_engine{CreateEngine(false)} {\n",
        )
        ram_header = write(
            root,
            "src/core/run_ahead_ram.h",
            "static constexpr std::size_t PAGE_SIZE = 4096;\n",
        )
        ram_cpp = write(
            root,
            "src/core/run_ahead_ram.cpp",
            "const std::size_t page_size = PAGE_SIZE;\n" * 23,
        )
        core_cmake = write(
            root,
            "src/core/CMakeLists.txt",
            'if (ANDROID AND "arm64" IN_LIST ARCHITECTURE)\n',
        )
        core_cpp = write(
            root,
            "src/core/core.cpp",
            "        !Core::NCE::NativeExecutionWanted() &&\n",
        )
        hitch_tracker = write(
            root,
            "src/common/hitch_tracker.cpp",
            "const auto of = [&](GpuCall call) { return calls[static_cast<std::size_t>(call)]; };\n"
            "        {\n"
            "            const auto of = [&](DrawSite what) { return sites[static_cast<std::size_t>(what)]; };\n"
            "            const double draws = of(DrawSite::Draws);\n"
            "            const auto share = [&](DrawSite what) { return 100.0 * of(what); };\n"
            "        }\n"
            "        Detail::CommandListWords& list_words = Detail::ListWords();\n",
        )
        input_main = write(
            root,
            "src/input_common/main.cpp",
            "const auto native_button{static_cast<Settings::NativeButton::Values>(button)};\\n"
            "const auto native_analog{static_cast<Settings::NativeAnalog::Values>(analog)};\\n",
        )
        files = (
            error_cpp,
            pica_cpp,
            pica_core_cpp,
            ram_header,
            ram_cpp,
            core_cmake,
            core_cpp,
            hitch_tracker,
            input_main,
        )

        command = [sys.executable, str(patcher), str(root)]
        subprocess.run(command, check=True)
        after_first = digest(list(files))

        subprocess.run(command, check=True)
        after_second = digest(list(files))
        if after_first != after_second:
            raise SystemExit("patcher is not idempotent: second pass changed files")

        if "(defined(ANDROID) && !defined(HAVE_LIBRETRO))" in error_cpp.read_text():
            raise SystemExit("Android strerror_r condition was not patched")
        pica = pica_cpp.read_text()
        if ".Value()" not in pica or "inverted ? 0u :" not in pica:
            raise SystemExit("PICA BitField conversions were not patched")
        pica_core = pica_core_cpp.read_text(encoding="utf-8")
        expected_initializers = (
            "    : list_repeat{std::make_unique<ListRepeat>()}, memory{memory_},\n"
            "      debug_context{std::move(debug_context_)},\n"
            "      geometry_pipeline{regs.internal, gs_unit, gs_setup},\n"
            "      shader_engine{CreateEngine(Settings::values.use_shader_jit.GetValue())},\n"
            "      few_vertices_engine{CreateEngine(false)} {"
        )
        if pica_core.count(expected_initializers) != 1:
            raise SystemExit("PicaCore initializers do not follow member declaration order")
        for path in (ram_header, ram_cpp):
            if "RUN_AHEAD_PAGE_SIZE" not in path.read_text():
                raise SystemExit(f"run-ahead page-size rename missing in {path}")
        cmake_core = core_cmake.read_text()
        expected_condition = 'if (ANDROID AND "arm64" IN_LIST ARCHITECTURE AND NOT ENABLE_LIBRETRO)'
        if cmake_core.count(expected_condition) != 1:
            raise SystemExit("Android Libretro build still enables the separate NCE runner")
        core = core_cpp.read_text()
        expected_guard = (
            "#ifdef CITRA_NCE\n"
            "        !Core::NCE::NativeExecutionWanted() &&\n"
            "#endif"
        )
        if core.count(expected_guard) != 1:
            raise SystemExit("NativeExecutionWanted guard missing or duplicated")
        native_inputs = input_main.read_text(encoding="utf-8")
        if "[[maybe_unused]] const auto native_button" not in native_inputs:
            raise SystemExit("Libretro native button variable warning was not suppressed")
        if "[[maybe_unused]] const auto native_analog" not in native_inputs:
            raise SystemExit("Libretro native analog variable warning was not suppressed")
        hitch = hitch_tracker.read_text(encoding="utf-8")
        if "const auto of = [&](GpuCall call)" not in hitch:
            raise SystemExit("the enclosing GpuCall lambda was unexpectedly changed")
        if "const auto site_value = [&](DrawSite what)" not in hitch:
            raise SystemExit("DrawSite lambda was not renamed for MSVC")
        if "site_value(DrawSite::Draws)" not in hitch or "site_value(what)" not in hitch:
            raise SystemExit("not all DrawSite lambda calls were renamed")
        if "of(DrawSite::Draws)" in hitch or "of(what)" in hitch:
            raise SystemExit("shadowing DrawSite lambda calls remain")

    print("Azahar-RF patcher test passed (two idempotent passes).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
