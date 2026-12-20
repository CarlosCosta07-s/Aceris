#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "\${BASH_SOURCE[0]}")/.." && pwd)"
SOURCE="$ROOT/vendor/azahar-rf"
MODE="\${1:---host}"
if [[ "$MODE" != "--host" ]]; then
    echo "Usage: $0 [--host] [BUILD_DIR]" >&2
    echo "The initial Libretro bridge is currently configured for the host software renderer." >&2
    exit 2
fi
BUILD_DIR="\${2:-$ROOT/build/azahar-rf-libretro-host}"

if [[ ! -f "$SOURCE/CMakeLists.txt" ]]; then
    echo "Azahar-RF submodule is missing. Run:" >&2
    echo "  git submodule update --init --recursive" >&2
    exit 1
fi

cmake -S "$SOURCE" -B "$BUILD_DIR" \
    -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_POSITION_INDEPENDENT_CODE=ON \
    -DENABLE_LIBRETRO=ON \
    -DENABLE_QT=OFF \
    -DENABLE_SDL2=OFF \
    -DENABLE_TESTS=OFF \
    -DENABLE_ROOM=OFF \
    -DENABLE_ROOM_STANDALONE=OFF \
    -DENABLE_WEB_SERVICE=OFF \
    -DENABLE_SCRIPTING=OFF \
    -DENABLE_GDBSTUB=OFF \
    -DENABLE_OPENAL=OFF \
    -DENABLE_CUBEB=OFF \
    -DENABLE_LIBUSB=OFF \
    -DENABLE_FFMPEG=OFF \
    -DENABLE_OPENGL=OFF \
    -DENABLE_VULKAN=OFF \
    -DENABLE_SOFTWARE_RENDERER=ON \
    -DENABLE_BUILTIN_KEYBLOB=OFF \
    -DENABLE_SSE42=OFF \
    -DENABLE_NATIVE_OPTIMIZATION=OFF \
    -DENABLE_LTO=OFF

cmake --build "$BUILD_DIR" --config Release --target azahar_libretro --parallel "\${CMAKE_BUILD_PARALLEL_LEVEL:-2}"

echo
echo "Built Libretro artifacts:"
find "$BUILD_DIR/bin" -type f -name 'azahar_libretro*' -print 2>/dev/null || true
