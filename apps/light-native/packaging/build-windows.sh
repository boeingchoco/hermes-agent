#!/usr/bin/env bash
# Build the Windows exe and its installer on Linux: build-windows.sh OUT_DIR
#
# Needs in the environment (see README.md):
#   LLVM_MINGW        bin folder of llvm-mingw (x86_64, ucrt)
#   MAKENSIS          makensis with the WinShell plugin (electron-builder's bundle has it)
set -euo pipefail

out=$(realpath -m "${1:?usage: build-windows.sh OUT_DIR}")
here=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$here")
: "${LLVM_MINGW:?}" "${MAKENSIS:?}"
# GPUI's shaders, compiled ahead because Microsoft's compiler does not run here. See README.md.
export GPUI_SHADERS_DIR=${GPUI_SHADERS_DIR:-$here/shaders}
target=x86_64-pc-windows-gnullvm
jobs=${CARGO_BUILD_JOBS:-4}

export PATH=$PATH:$LLVM_MINGW
export CARGO_TARGET_X86_64_PC_WINDOWS_GNULLVM_LINKER=x86_64-w64-mingw32-clang
export CC_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang
export CXX_x86_64_pc_windows_gnullvm=x86_64-w64-mingw32-clang++
export AR_x86_64_pc_windows_gnullvm=llvm-ar
export WINDRES=$LLVM_MINGW/x86_64-w64-mingw32-windres
unset RUSTFLAGS

cd "$root"
capped=()
if command -v systemd-run >/dev/null && systemctl --user show-environment >/dev/null 2>&1; then
  capped=(systemd-run --user --scope -q -p MemoryMax=6G -p MemorySwapMax=1G --)
fi
"${capped[@]}" cargo build --release --locked -j "$jobs" --target "$target" -p hermes-light

exe=${CARGO_TARGET_DIR:-$root/target}/$target/release/hermes-light-native.exe
version=$(cargo pkgid -p hermes-light | sed 's/.*[#@]//')

# Only DLLs that come with Windows may be imported.
imports=$("$LLVM_MINGW/llvm-readobj" --coff-imports "$exe" | sed -n 's/^  Name: //p' | sort -fu)
[ -n "$imports" ] || { echo "cannot read the imports of $exe" >&2; exit 1; }
odd=$(grep -Eiv '^(api-ms-win-[a-z0-9-]+|kernel32|kernelbase|ntdll|user32|gdi32|gdiplus|icuuc|advapi32|shell32|shlwapi|shcore|ole32|oleaut32|combase|comctl32|comdlg32|bcrypt|bcryptprimitives|crypt32|secur32|ws2_32|iphlpapi|userenv|uxtheme|dwmapi|dwrite|d2d1|d3d11|d3d12|dxgi|dcomp|imm32|version|winmm|propsys|usp10|uiautomationcore|dbghelp|powrprof|setupapi|cfgmgr32|directmanipulation|windowscodecs|ncrypt|rpcrt4|psapi|wtsapi32|winspool|oleacc)\.(dll|drv)$' <<<"$imports" || true)
if [ -n "$odd" ]; then
  echo "the exe needs DLLs that Windows does not ship:" >&2
  echo "$odd" >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
python3 -I "$here/licenses.py" "$work/licenses"
mkdir -p "$out"
installer=$out/Hermes-Light-Native-Setup-$version-x64.exe
size_kb=$((($(stat -c %s "$exe") + $(du -sb "$work/licenses" | cut -f1)) / 1024))
cd "$here"
"$MAKENSIS" -V2 -WX "-DAPP_EXE=$exe" "-DOUT_FILE=$installer" "-DVERSION=$version" "-DVERSION4=$version.0" \
  "-DSIZE_KB=$size_kb" "-DLICENSE_DIR=$work/licenses" installer.nsi
cp "$exe" "$out/hermes-light-native-$version-x64.exe"
(cd "$out" && sha256sum "$(basename "$installer")" "hermes-light-native-$version-x64.exe" | tee SHA256SUMS)
ls -l "$out"
