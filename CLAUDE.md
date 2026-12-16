# Dragonglass

A KSP mod that hosts a web-based UI inside the game, rendered in CEF (Chromium Embedded Framework). CEF runs in a sidecar process and shares a GPU texture with KSP — IOSurface on macOS, DXGI shared NT handle on Windows, DMA-BUF / Vulkan `OPAQUE_FD` → `GL_EXT_memory_object_fd` on Linux — for compositing.

Dragonglass is **pure infrastructure**: installing it alone produces no visible UI change. Other mods plug in views by publishing entries into `SceneMapTopic` (scene → module specifier) and navigating via `VirtualSceneTopic`; the DG hud shell dynamic-imports the module and mounts its default-exported Svelte component.

## Architecture

Three languages, three build systems, one monorepo:

- **`crates/`** — Rust (Cargo workspace at repo root). The CEF sidecar and the Windows native plugin.
- **`mod/`** — C# (MSBuild) + native Obj-C/C++ (just). The KSP plugin.
- **`ui/`** — TypeScript/Svelte (npm workspaces, Vite). The web UI.

### Crates

- `dg-sidecar` — CEF host binary. Runs the browser, reads input events from SHM, publishes shared-texture handles.
- `dg-shm` — Shared-memory signaling (4096-byte file: seqlock header + input ring buffer). Carries the canvas handle (sidecar→plugin) and input events (plugin→sidecar). Must stay in lockstep with `mod/Dragonglass.Hud/src/Layout.cs`.
- `dg-gpu` — Cross-platform GPU texture sharing: `iosurface_bridge` (macOS, IOSurface/Metal), `d3d11_bridge` (Windows, D3D11 keyed-mutex shared NT handle), and `vulkan_bridge` + `shm_canvas` + `linux_ipc` (Linux, DMA-BUF → Vulkan un-premul → `OPAQUE_FD` over Unix socket, with automatic double-buffered `memfd` CPU fallback for Xvfb/VNC/UUID-mismatch or `DRAGONGLASS_FORCE_CPU=1`).
- `dg-hud-plugin-win` — Rust cdylib producing `DgHudNative.dll` for Windows (the C# `[DllImport("DgHudNative")]` target). Receives the DXGI handle and blits via D3D11.
- `dg-hud-plugin-linux` — Rust cdylib producing `libDgHudNative.so` for Linux (`[DllImport("DgHudNative")]`). Imports the Vulkan `OPAQUE_FD` canvas into Unity's GLX OpenGL Core context via `GL_EXT_memory_object_fd` (or uploads from the `memfd` `ShmCanvas` on CPU fallback), with full punch-through stream compositing and pixel sampling.

### Mod

- `Dragonglass.Hud` — KSP HUD addon. Spawns sidecar at startup, composites CEF output via the native plugin in the Flight scene.
- `Dragonglass.Telemetry` — WebSocket telemetry server broadcasting flight, engine, part-catalog, staging, and PAW state to any connected UI. Topics live under `src/Topics/` with installers that wire them onto `SubscriptionBus`.
- `native/darwin-universal/` — `DgHudNative.bundle` — C++/Obj-C Unity rendering plugin. Zero-copy GPU blit via OpenGL/Metal. The Windows equivalent is the `dg-hud-plugin-win` crate above.

### UI

- `@dragonglass/instruments` — Reusable flight instrument components (Navball, tapes, readouts, clock, PunchThrough, DragonglassRoot). Library other mods consume.
- `@dragonglass/telemetry` — Telemetry client: WebSocket transport, smoothing, simulated source for offline dev, Svelte stores.
- `@dragonglass/hud` — Boot shell. Wraps `DragonglassRoot` (mounts the punch-through provider) and routes via `SceneMapTopic` + `VirtualSceneTopic`. Renders nothing on its own.
- `@dragonglass/workbench` — Experimentation app (not shipped).

### Headless mode

`HudRuntime` (`mod/Dragonglass.Hud/src/HudRuntime.cs`) decides once at startup whether the HUD can run: not when `DRAGONGLASS_HEADLESS` is set, the graphics device is `Null` (`-nographics`), KSP is in batch mode, or the native plugin can't be probed. When inactive it logs one `HUD disabled: <reason>` line, the sidecar is never spawned, `DragonglassHudAddon` / `PortraitCapture` disable themselves, and every `NativeBridge` / `SidecarHost` call is a no-op — so mods built against the managed API run unchanged. `Dragonglass.Telemetry` is independent of all this and stays up (WebSocket on `127.0.0.1:8787`), which is what KSP-in-the-loop tests attach to.

- New code that touches the native plugin or the sidecar goes through `NativeBridge` / `SidecarHost` (already guarded) or checks `HudRuntime.Active` — never a bare `[DllImport("DgHudNative")]` or a try/catch around a per-frame call.
- `just install-headless <ksp-path>` installs just the managed DLLs (for headless `-batchmode -nographics` KSP test runs where no sidecar or native plugin is needed).

## Build

Requires: `just`, `cargo`, `dotnet`, `npm` (Xcode CLT on macOS).

```
just build                  # everything (macOS-host targets)
just ui-dev                 # hud shell dev server
just ui-build               # typecheck + production build
just sidecar-bundle         # build + bundle macOS CEF sidecar .app
just sidecar-bundle-windows # build + stage Windows CEF sidecar
just sidecar-bundle-linux   # build + stage Linux CEF sidecar
just mod-build              # dotnet build
just native-build-darwin    # macOS native plugin (DgHudNative.bundle)
just native-build-windows   # Windows native plugin (DgHudNative.dll)
just native-build-linux     # Linux native plugin (libDgHudNative.so)
just install <ksp-path>     # build + install into a KSP directory (auto-detects host platform)
just install-headless <ksp-path>  # managed DLLs only (headless KSP / Linux test box)
```

## IPC

See `docs/ipc.md` for the shared-memory spec. The SHM file is 4096 bytes (one page): a seqlock header (bytes 0–127) carrying the per-platform canvas handle from sidecar to plugin, and an input ring buffer (bytes 128–4095) carrying mouse, wheel, resize, navigate, and keyboard events from plugin to sidecar. The plugin reads the canvas handle each frame and wraps the surface as a platform-native external texture for compositing.

## Key invariants

- `crates/dg-shm/src/layout.rs` and `mod/Dragonglass.Hud/src/Layout.cs` must define identical byte offsets. Any change to one must be mirrored in the other.
