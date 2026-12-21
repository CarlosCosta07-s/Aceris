#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SOURCE="$ROOT/vendor/azahar-rf"
MODE="${1:---host}"
if [[ "$MODE" != "--host" && "$MODE" != "--android" ]]; then
    echo "Usage: $0 [--host|--android] [BUILD_DIR]" >&2
    exit 2
fi
if [[ $# -gt 0 ]]; then shift; fi

if [[ "$MODE" == "--host" ]]; then
    DEFAULT_BUILD_DIR="$ROOT/build/azahar-rf-libretro-host"
else
    DEFAULT_BUILD_DIR="$ROOT/build/azahar-rf-libretro-android-arm64"
fi
BUILD_DIR="${1:-$DEFAULT_BUILD_DIR}"

if [[ ! -f "$SOURCE/CMakeLists.txt" ]]; then
    echo "Azahar-RF submodule is missing. Run:" >&2
    echo "  git submodule update --init --recursive" >&2
    exit 1
fi

# Python command can be overridden for Windows Git Bash.
PYTHON="${PYTHON:-python3}"

# Apply narrowly scoped host-toolchain compatibility fixes without moving the
# pinned upstream revision. The patcher is idempotent and fails on unknown source.
"$PYTHON" "$ROOT/tools/patch_azahar_rf.py" "$SOURCE"

CMAKE_ARGS=(
    -DCMAKE_BUILD_TYPE=Release
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON
    -DENABLE_LIBRETRO=ON
    -DENABLE_QT=OFF
    -DENABLE_SDL2=OFF
    -DENABLE_TESTS=OFF
    -DENABLE_ROOM=OFF
    -DENABLE_ROOM_STANDALONE=OFF
    -DENABLE_WEB_SERVICE=OFF
    -DENABLE_SCRIPTING=OFF
    -DENABLE_GDBSTUB=OFF
    -DENABLE_OPENAL=OFF
    -DENABLE_CUBEB=OFF
    -DENABLE_LIBUSB=OFF
    -DENABLE_FFMPEG=OFF
    -DENABLE_OPENGL=OFF
    -DENABLE_VULKAN=OFF
    -DENABLE_SOFTWARE_RENDERER=ON
    -DENABLE_BUILTIN_KEYBLOB=OFF
    -DENABLE_SSE42=OFF
    -DENABLE_NATIVE_OPTIMIZATION=OFF
    -DENABLE_LTO=OFF
)

if [[ "$MODE" == "--android" ]]; then
    NDK="${ANDROID_NDK:-${ANDROID_NDK_HOME:-}}"
    if [[ -z "$NDK" || ! -f "$NDK/build/cmake/android.toolchain.cmake" ]]; then
        echo "Set ANDROID_NDK or ANDROID_NDK_HOME to an installed Android NDK." >&2
        exit 1
    fi

    # Azahar-RF disables its software renderer by default on Android. For this
    # first ABI bridge, enable the portable fallback so frames can be transferred
    # without requiring a shared Vulkan/OpenGL context with the Rust frontend.
    "$PYTHON" - "$SOURCE/CMakeLists.txt" <<'PY'
import pathlib
import sys
path = pathlib.Path(sys.argv[1])
text = path.read_text()
old = 'CMAKE_DEPENDENT_OPTION(ENABLE_SOFTWARE_RENDERER "Enables the software renderer" ON "NOT ANDROID" OFF)'
new = 'CMAKE_DEPENDENT_OPTION(ENABLE_SOFTWARE_RENDERER "Enables the software renderer" ON "NOT IOS" OFF)'
if old in text:
    path.write_text(text.replace(old, new))
elif new not in text:
    raise SystemExit("Could not locate ENABLE_SOFTWARE_RENDERER option in Azahar-RF CMakeLists.txt")
PY
    CMAKE_ARGS+=(
        "-DCMAKE_TOOLCHAIN_FILE=$NDK/build/cmake/android.toolchain.cmake"
        -DANDROID_ABI=arm64-v8a
        -DANDROID_PLATFORM=android-26
    )
fi

cmake -S "$SOURCE" -B "$BUILD_DIR" "${CMAKE_ARGS[@]}"
cmake --build "$BUILD_DIR" --config Release --target azahar_libretro --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-2}"

echo
echo "Built Libretro artifacts:"
find "$BUILD_DIR/bin" -type f \( -name 'azahar_libretro*' -o -name 'libazahar_libretro*' \) -print 2>/dev/null || true
