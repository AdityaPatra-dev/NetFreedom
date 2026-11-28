#!/usr/bin/env bash
# ==============================================================================
# NetFreedom Apple (iOS & macOS) Frameworks Build Script
# Compiles HevSocks5Tunnel.xcframework, ByeDPI.xcframework, and macOS CLI binary:
#   - iOS Device (iphoneos arm64)
#   - iOS Simulator (iphonesimulator x86_64 + arm64)
#   - macOS (macosx universal x86_64 + arm64)
# ==============================================================================

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
BYEDPI_DIR="${ROOT_DIR}/third_party/byedpi"
BRIDGE_DIR="${ROOT_DIR}/apps/apple/PacketTunnel"
OUTPUT_DIR="${ROOT_DIR}/dist/apple"
APP_FRAMEWORKS_DIR="${ROOT_DIR}/apps/apple/Frameworks"

echo "=== NetFreedom Apple Frameworks & Native Engine Builder ==="

if [[ "$OSTYPE" != "darwin"* ]]; then
    echo "[-] This script must be executed on macOS with Xcode command-line tools."
    echo "[-] Current OS: ${OSTYPE}"
    exit 1
fi

mkdir -p "${OUTPUT_DIR}" "${APP_FRAMEWORKS_DIR}"

# ------------------------------------------------------------------------------
# [1/4] Build HevSocks5Tunnel.xcframework
# ------------------------------------------------------------------------------
echo "[1/4] Building HevSocks5Tunnel.xcframework..."
cd "${ROOT_DIR}/third_party/hev-socks5-tunnel"
git submodule update --init --recursive
chmod +x build-apple.sh
./build-apple.sh
rm -rf "${APP_FRAMEWORKS_DIR}/HevSocks5Tunnel.xcframework" "${OUTPUT_DIR}/HevSocks5Tunnel.xcframework"
cp -R "${ROOT_DIR}/third_party/hev-socks5-tunnel/HevSocks5Tunnel.xcframework" "${APP_FRAMEWORKS_DIR}/"
cp -R "${ROOT_DIR}/third_party/hev-socks5-tunnel/HevSocks5Tunnel.xcframework" "${OUTPUT_DIR}/"

# ------------------------------------------------------------------------------
# [2/4] Build ByeDPI.xcframework (Static libciadpi.a for iOS, Simulator, macOS)
# ------------------------------------------------------------------------------
echo "[2/4] Building ByeDPI.xcframework..."
WORK_DIR="/tmp/netfreedom-byedpi-xcf"
rm -rf "${WORK_DIR}"
mkdir -p "${WORK_DIR}/headers" \
         "${WORK_DIR}/iphoneos" \
         "${WORK_DIR}/iphonesimulator/arm64" \
         "${WORK_DIR}/iphonesimulator/x86_64" \
         "${WORK_DIR}/macosx/arm64" \
         "${WORK_DIR}/macosx/x86_64"

cp "${BRIDGE_DIR}/ios_bridge.h" "${WORK_DIR}/headers/ios_bridge.h"
cat << 'EOF' > "${WORK_DIR}/headers/module.modulemap"
module ByeDPI {
    header "ios_bridge.h"
    export *
}
EOF

BYEDPI_SOURCES=(
    "${BYEDPI_DIR}/conev.c"
    "${BYEDPI_DIR}/desync.c"
    "${BYEDPI_DIR}/extend.c"
    "${BYEDPI_DIR}/mpool.c"
    "${BYEDPI_DIR}/packets.c"
    "${BYEDPI_DIR}/proxy.c"
    "${BYEDPI_DIR}/main.c"
    "${BRIDGE_DIR}/ios_bridge.c"
)

compile_byedpi_static() {
    local sdk="$1"
    local target="$2"
    local min_flag="$3"
    local out_dir="$4"
    local sdk_path
    sdk_path="$(xcrun --sdk "${sdk}" --show-sdk-path)"

    local objs=()
    for src_path in "${BYEDPI_SOURCES[@]}"; do
        local base_name
        base_name="$(basename "${src_path}")"
        local extra=""
        if [[ "${base_name}" == "main.c" ]]; then
            extra="-Dmain=ciadpi_main"
        fi
        local obj="${out_dir}/${base_name%.c}.o"
        clang -O2 -Wall -Wno-unused-function -D_GNU_SOURCE ${extra} \
            -isysroot "${sdk_path}" -target "${target}" "${min_flag}" \
            -I"${BYEDPI_DIR}" -I"${BRIDGE_DIR}" -c "${src_path}" -o "${obj}"
        objs+=("${obj}")
    done
    libtool -static -o "${out_dir}/libciadpi.a" "${objs[@]}"
}

compile_byedpi_static "iphoneos" "arm64-apple-ios15.0" "-mios-version-min=15.0" "${WORK_DIR}/iphoneos"
compile_byedpi_static "iphonesimulator" "arm64-apple-ios15.0-simulator" "-mios-simulator-version-min=15.0" "${WORK_DIR}/iphonesimulator/arm64"
compile_byedpi_static "iphonesimulator" "x86_64-apple-ios15.0-simulator" "-mios-simulator-version-min=15.0" "${WORK_DIR}/iphonesimulator/x86_64"
lipo -create "${WORK_DIR}/iphonesimulator/arm64/libciadpi.a" "${WORK_DIR}/iphonesimulator/x86_64/libciadpi.a" -output "${WORK_DIR}/iphonesimulator/libciadpi.a"

compile_byedpi_static "macosx" "arm64-apple-macos12.0" "-mmacosx-version-min=12.0" "${WORK_DIR}/macosx/arm64"
compile_byedpi_static "macosx" "x86_64-apple-macos12.0" "-mmacosx-version-min=12.0" "${WORK_DIR}/macosx/x86_64"
lipo -create "${WORK_DIR}/macosx/arm64/libciadpi.a" "${WORK_DIR}/macosx/x86_64/libciadpi.a" -output "${WORK_DIR}/macosx/libciadpi.a"

rm -rf "${APP_FRAMEWORKS_DIR}/ByeDPI.xcframework" "${OUTPUT_DIR}/ByeDPI.xcframework"
xcodebuild -create-xcframework \
    -library "${WORK_DIR}/iphoneos/libciadpi.a" -headers "${WORK_DIR}/headers" \
    -library "${WORK_DIR}/iphonesimulator/libciadpi.a" -headers "${WORK_DIR}/headers" \
    -library "${WORK_DIR}/macosx/libciadpi.a" -headers "${WORK_DIR}/headers" \
    -output "${APP_FRAMEWORKS_DIR}/ByeDPI.xcframework"

cp -R "${APP_FRAMEWORKS_DIR}/ByeDPI.xcframework" "${OUTPUT_DIR}/"
rm -rf "${WORK_DIR}"

# ------------------------------------------------------------------------------
# [3/4] Build ByeDPI (ciadpi) standalone CLI for macOS universal
# ------------------------------------------------------------------------------
echo "[3/4] Building ByeDPI (ciadpi) for macOS universal (arm64 + x86_64)..."
CLI_SOURCES=(
    "${BYEDPI_DIR}/conev.c"
    "${BYEDPI_DIR}/desync.c"
    "${BYEDPI_DIR}/extend.c"
    "${BYEDPI_DIR}/mpool.c"
    "${BYEDPI_DIR}/packets.c"
    "${BYEDPI_DIR}/proxy.c"
    "${BYEDPI_DIR}/main.c"
)

clang -O2 -Wall -D_GNU_SOURCE -target arm64-apple-macos11.0 "${CLI_SOURCES[@]}" -o /tmp/ciadpi-macos-arm64
clang -O2 -Wall -D_GNU_SOURCE -target x86_64-apple-macos10.15 "${CLI_SOURCES[@]}" -o /tmp/ciadpi-macos-x86_64
lipo -create /tmp/ciadpi-macos-arm64 /tmp/ciadpi-macos-x86_64 -output "${OUTPUT_DIR}/ciadpi-macos-universal"

# ------------------------------------------------------------------------------
# [4/4] Package Apple distribution artifacts
# ------------------------------------------------------------------------------
echo "[4/4] Packaging Apple distribution artifacts..."
cd "${OUTPUT_DIR}"
zip -r "NetFreedom-Apple-HevSocks5Tunnel.xcframework.zip" "HevSocks5Tunnel.xcframework"
zip -r "NetFreedom-Apple-ByeDPI.xcframework.zip" "ByeDPI.xcframework"

echo "=== Apple Frameworks Built Successfully! ==="
ls -lh "${OUTPUT_DIR}"
