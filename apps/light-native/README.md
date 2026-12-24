# Hermes Light Native

A remote-only Hermes desktop client for Windows, written in Rust. It does the job of Hermes Light (the
Electron client in `apps/desktop`) without a browser engine: [GPUI](https://crates.io/crates/gpui) draws the
window on the GPU. It needs a running Hermes gateway, v1.1.0 or later, on another machine or on this one.

It installs beside the Electron app and shares nothing with it. Connections saved there can be imported.

| | |
|---|---|
| Program | `%LOCALAPPDATA%\Programs\HermesLightNative` |
| Settings, saved connections, log | `%APPDATA%\HermesLightNative` (`HERMES_LIGHT_DATA` changes it) |
| Needs | Windows 10 1903 or later, x64, Direct3D 11 |

## Layout

- `crates/hermes-client`: sign-in, HTTP and WebSocket transport, reconnect and replay, saved connections,
  and the transcript (server events in, drawable rows out). It knows nothing about the UI.
- `crates/hermes-light`: the window.
- `assets`: icon, fonts, and `strings.json` with every text in English and Korean.
- `packaging`: installer script, licence collector, and the Windows build.

## Develop on Linux

    cargo run -p hermes-light
    cargo test -p hermes-client

Needs the usual X11/Wayland, fontconfig and Vulkan development packages. The tests named `live_*` need a
running test gateway and skip themselves without one; `crates/hermes-client/tests/live/mod.rs` says which.

## Build the Windows installer on Linux

    export LLVM_MINGW=/path/to/llvm-mingw/bin
    export MAKENSIS=/path/to/makensis
    packaging/build-windows.sh dist

- `LLVM_MINGW`: a [llvm-mingw](https://github.com/mstorsjo/llvm-mingw) release (x86_64, ucrt).
- `MAKENSIS`: NSIS 3 with the WinShell plugin. electron-builder's NSIS bundle has both.

`packaging/shaders` holds GPUI's HLSL shaders in compiled form, because the build of GPUI calls `fxc.exe`,
which only runs on Windows. They belong to the pinned GPUI version. After an update, compile them again with
`shaderc.c` (built by llvm-mingw, run under Wine beside Microsoft's `d3dcompiler_47.dll`).

The script refuses an exe that imports a DLL Windows does not ship. The result is not code-signed, so
SmartScreen warns on the first start.
