# Dragonglass — top-level build orchestration

default:
    @just --list

# --- TypeScript (ui/) ---

ui-dev:
    cd ui && npm run dev

ui-dev-workbench:
    cd ui && npm run dev:workbench

# Typechecks first so build never ships a bundle that wouldn't pass CI.
ui-build: ui-typecheck
    cd ui && npm run build

# Build the Dragonglass runtime: ESM bundles published under known
# import-map specifiers (svelte, three, threlte, instruments,
# telemetry/*, hud). Emitted under ui/runtime/dist/. Consumed by
# the sidecar's static server at /<mod>/UI/_runtime/.
ui-runtime-build:
    cd ui && npm -w @dragonglass/runtime run build

# Project-graph TS check (root `npm run typecheck` is `tsc -b`) plus
# svelte-check on each app workspace — the latter is what catches
# Svelte template errors and stricter checks like unused class fields,
# both of which `tsc -b` silently skips.
ui-typecheck:
    cd ui && npm run typecheck && npm run typecheck --workspaces --if-present

# --- Rust (crates/) ---

sidecar-check:
    cargo check

sidecar-test:
    cargo test

# Build sidecar binaries, assemble macOS .app bundle, and ad-hoc codesign.
# Requires bundle-cef-app: cargo install cef --features build-util --bin bundle-cef-app
sidecar-bundle:
    #!/usr/bin/env bash
    set -euo pipefail

    if ! command -v bundle-cef-app &>/dev/null; then
        echo "bundle-cef-app not found in PATH" >&2
        echo "Install it once via: cargo install cef --features build-util --bin bundle-cef-app" >&2
        exit 1
    fi

    : "${CEF_PATH:=$HOME/.local/share/cef}"
    export CEF_PATH

    rm -rf crates/dg-sidecar/target/bundle
    cd crates/dg-sidecar
    bundle-cef-app dg-sidecar \
        -o target/bundle \
        -i dev.dragonglass.sidecar \
        -d "Dragonglass Sidecar" \
        -v 0.1.0

    # Mark as an agent app so it doesn't appear in the Dock or Cmd-Tab.
    /usr/libexec/PlistBuddy -c "Add :LSUIElement bool true" \
        target/bundle/dg-sidecar.app/Contents/Info.plist

    echo "Signing dg-sidecar.app..."
    codesign -f -s - --deep target/bundle/dg-sidecar.app >/dev/null
    echo "Built → crates/dg-sidecar/target/bundle/dg-sidecar.app"

# Build sidecar binaries + stage CEF Windows runtime next to them so
# dg-sidecar.exe is self-contained. The cef-dll-sys build script
# extracts the CEF distribution under target/<profile>/build/cef-dll-sys-*/out/
# cef_windows_x86_64/ — we copy the runtime DLLs, pak/data files, and
# locales/ out of there. Resulting layout: target/bundle/windows-x64/
# contains dg-sidecar.exe, dg-sidecar-helper.exe, and everything CEF
# needs to boot.
sidecar-bundle-windows:
    #!/usr/bin/env bash
    set -euo pipefail

    out="target/bundle/windows-x64"
    rm -rf "$out"
    mkdir -p "$out"

    echo "Building dg-sidecar + dg-sidecar-helper (release)..."
    cargo build --release --bin dg-sidecar --bin dg-sidecar-helper

    cp target/release/dg-sidecar.exe        "$out/"
    cp target/release/dg-sidecar-helper.exe "$out/"

    # Locate the most recently built CEF extraction. The hash in the
    # path varies per cargo metadata — pick the newest match.
    cef_dir=$(ls -dt target/release/build/cef-dll-sys-*/out/cef_windows_x86_64 2>/dev/null | head -1)
    if [ -z "$cef_dir" ] || [ ! -d "$cef_dir" ]; then
        echo "error: CEF distribution not found under target/release/build/cef-dll-sys-*/out/" >&2
        echo "       run 'cargo build --release' first — it extracts CEF as a build step." >&2
        exit 1
    fi
    echo "Staging CEF runtime from $cef_dir"

    # Runtime DLLs + data. The SDK pieces (include/, libcef_dll/,
    # cmake/, libcef.lib, CMakeLists.txt, archive.json, CREDITS.html,
    # bootstrap*.exe) are *not* needed at runtime and stay in target/.
    cp "$cef_dir"/*.dll "$out/"
    cp "$cef_dir"/*.pak "$out/"
    cp "$cef_dir"/*.bin "$out/" 2>/dev/null || true
    cp "$cef_dir"/*.dat "$out/"
    cp "$cef_dir"/*.json "$out/" 2>/dev/null || true
    cp -R "$cef_dir/locales" "$out/"

    echo "Built → $out"

# Build sidecar binaries + stage Linux CEF runtime next to them so
# dg-sidecar is self-contained (linked with -Wl,-rpath,$ORIGIN).
# Locates cef_linux_x86_64 via CEF_PATH or cargo's build-script JSON
# metadata (works with both default target/ and custom cargo build-dir).
# Resulting layout: target/bundle/linux-x64/ contains dg-sidecar,
# dg-sidecar-helper, libcef.so (stripped), and CEF resources/locales.
sidecar-bundle-linux:
    #!/usr/bin/env bash
    set -euo pipefail

    out="target/bundle/linux-x64"
    rm -rf "$out"
    mkdir -p "$out"

    echo "Building dg-sidecar + dg-sidecar-helper (release)..."
    cargo build --release --bin dg-sidecar --bin dg-sidecar-helper

    cp target/release/dg-sidecar        "$out/"
    cp target/release/dg-sidecar-helper "$out/"

    cef_dir=""
    if [ -n "${CEF_PATH:-}" ] && [ -f "$CEF_PATH/libcef.so" ]; then
        cef_dir="$CEF_PATH"
    else
        cef_dir=$(cargo build --release --bin dg-sidecar --message-format=json 2>/dev/null \
            | python3 -c "import json, sys; print(next((p[7:] for l in sys.stdin if 'cef-dll-sys' in l for m in [json.loads(l)] if m.get('reason') == 'build-script-executed' for p in m.get('linked_paths', []) if p.startswith('native=')), ''))" || true)
    fi
    if [ -z "$cef_dir" ] || [ ! -f "$cef_dir/libcef.so" ]; then
        echo "error: Linux CEF distribution not found (set CEF_PATH or run cargo build --release)" >&2
        exit 1
    fi
    echo "Staging CEF runtime from $cef_dir"

    cp "$cef_dir"/*.so "$out/"
    cp "$cef_dir"/*.so.* "$out/" 2>/dev/null || true
    cp "$cef_dir"/*.pak "$out/"
    cp "$cef_dir"/*.bin "$out/" 2>/dev/null || true
    cp "$cef_dir"/*.dat "$out/"
    cp "$cef_dir"/*.json "$out/" 2>/dev/null || true
    rm -f "$out/archive.json"
    cp -R "$cef_dir/locales" "$out/"

    # CEF's Linux minimal tarball ships an unstripped 1.3 GB libcef.so
    # with DWARF debug info. Strip the staged copy so the dist zip stays
    # reasonable (~100 MB).
    if command -v strip >/dev/null 2>&1; then
        echo "Stripping debug symbols from staged libcef.so..."
        strip --strip-unneeded "$out/libcef.so"
    fi

    echo "Built → $out"

# --- C# (mod/) ---

mod-build config="Release":
    # `-t:Rebuild` instead of plain `build` to dodge .NET's incremental
    # cache: with mono / dotnet, edits to source files occasionally
    # don't invalidate the obj/ cache, so `dotnet build` reports
    # "Build succeeded" while emitting yesterday's IL. Rebuild forces
    # CoreCompile every time. The KSP DLLs are tiny (~100 KB); the
    # extra two seconds is invisible next to UI build + sidecar bundle.
    cd mod && dotnet build -c {{config}} -t:Rebuild

# --- Native plugin (mod/native/) ---

native-build-darwin:
    #!/usr/bin/env bash
    set -euo pipefail
    cd mod/native/darwin-universal

    src="src/DgHudNative.mm"
    incdir="include"
    bundle="out/DgHudNative.bundle"
    inner="$bundle/Contents/MacOS/DgHudNative"
    flat="out/libDgHudNative.dylib"

    mkdir -p out

    arches="-arch x86_64 -arch arm64"
    cxxflags="-ObjC++ -std=c++17 -fobjc-arc -fPIC -O2 $arches \
              -Wall -Wextra -Wno-unused-parameter -I$incdir"
    frameworks="-framework Foundation -framework AppKit -framework Metal \
                -framework OpenGL -framework IOSurface \
                -framework CoreFoundation"

    # Bundle dylib
    echo "Building $bundle..."
    mkdir -p "$bundle/Contents/MacOS"
    clang++ $cxxflags -dynamiclib $arches $frameworks \
        -install_name "@rpath/$bundle/Contents/MacOS/DgHudNative" \
        -o "$inner" "$src"
    echo "Exported symbols:"
    nm -gU "$inner" | grep -E 'DgHudNative_|UnityPluginLoad|UnityPluginUnload' || true

    # Flat sibling dylib (Mono PInvoke fallback)
    echo "Building $flat..."
    clang++ $cxxflags -dynamiclib $arches $frameworks \
        -install_name "@rpath/$flat" \
        -o "$flat" "$src"

    # Info.plist
    mkdir -p "$bundle/Contents"
    cat > "$bundle/Contents/Info.plist" <<'PLIST'
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>CFBundleExecutable</key><string>DgHudNative</string>
      <key>CFBundleIdentifier</key><string>dev.dragonglass.native</string>
      <key>CFBundleName</key><string>DgHudNative</string>
      <key>CFBundlePackageType</key><string>BNDL</string>
      <key>CFBundleVersion</key><string>0.1</string>
      <key>CFBundleShortVersionString</key><string>0.1</string>
    </dict>
    </plist>
    PLIST

    echo "Built: $(pwd)/$bundle"

# Build Linux native plugin (Rust cdylib -> libDgHudNative.so) and stage
# it under mod/native/linux-x64/out/. Parity with native-build-darwin/windows.
native-build-linux:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p dg-hud-plugin-linux
    mkdir -p mod/native/linux-x64/out
    cp target/release/libdg_hud_native_linux.so mod/native/linux-x64/out/libDgHudNative.so
    echo "Built → mod/native/linux-x64/out/libDgHudNative.so"

native-clean:
    rm -rf mod/native/darwin-universal/out mod/native/linux-x64/out mod/native/windows-x64/out

native-test: native-build-darwin
    #!/usr/bin/env bash
    set -euo pipefail
    cd mod/native/darwin-universal
    echo "Smoke-testing DgHudNative.bundle..."
    clang -o /tmp/dghudnative-smoke test/smoke.c
    /tmp/dghudnative-smoke ./out/DgHudNative.bundle/Contents/MacOS/DgHudNative

# Build Windows native plugin (Rust cdylib -> DgHudNative.dll) and stage
# it under mod/native/windows-x64/out/. Parity with native-build-darwin.
native-build-windows:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p dg-hud-plugin-win
    mkdir -p mod/native/windows-x64/out
    cp target/release/DgHudNative.dll mod/native/windows-x64/out/
    echo "Built → mod/native/windows-x64/out/DgHudNative.dll"

# --- Release packaging ---

# Generate combined third-party license notices (.NET + Rust deps).
# cargo-about is optional — without it we emit a stub marker so the
# downstream dist recipes still produce a zip.
notices:
    #!/usr/bin/env bash
    set -euo pipefail
    mkdir -p release
    if cargo about --version >/dev/null 2>&1; then
        cargo about generate about.hbs -o release/THIRD_PARTY_NOTICES_RUST 2>/dev/null
    else
        echo "cargo-about not installed — skipping Rust crate notices (install via: cargo install cargo-about)" >&2
        echo "Rust crate notices omitted (cargo-about not installed)." > release/THIRD_PARTY_NOTICES_RUST
    fi
    cat mod/THIRD_PARTY_NOTICES release/THIRD_PARTY_NOTICES_RUST > release/THIRD_PARTY_NOTICES

# Telemetry plugin: WebSocket server broadcasting vessel state (standalone)
dist-telemetry: (mod-build "Release")
    #!/usr/bin/env bash
    set -euo pipefail
    stage=$(mktemp -d)
    root="$stage/GameData/Dragonglass_Telemetry"

    mkdir -p "$root/Plugins"
    cp mod/Dragonglass.Telemetry/build/Dragonglass.Telemetry.dll "$root/Plugins/"

    cp LICENSE "$root/"

    mkdir -p release
    out="{{justfile_directory()}}/release/Dragonglass_Telemetry.zip"
    rm -f "$out"
    cd "$stage"
    case "$(uname -s)" in
        MINGW*|MSYS*|CYGWIN*)
            src_win=$(cygpath -w "$PWD/GameData")
            out_win=$(cygpath -w "$out")
            powershell.exe -NoProfile -Command "Compress-Archive -Path '$src_win' -DestinationPath '$out_win' -Force" >/dev/null
            ;;
        *)
            zip -qr "$out" GameData/
            ;;
    esac
    rm -rf "$stage"
    echo "Built → release/Dragonglass_Telemetry.zip"

# Hud mod: Core plugin + DG hud shell (platform-independent). DG is
# pure infrastructure — the shell mounts no UI of its own; other mods
# plug in views by publishing into SceneMapTopic. `ui-build` runs the
# full UI chain — instruments + runtime (which includes the hud shell
# as one of its entries) — so we don't list ui-runtime-build
# separately here.
dist-hud: ui-build (mod-build "Release") notices
    #!/usr/bin/env bash
    set -euo pipefail
    stage=$(mktemp -d)
    root="$stage/GameData/Dragonglass_Hud"

    # Core plugin + bundled Harmony. KSP doesn't provide Harmony
    # itself; Dragonglass.Hud uses Harmony for plugin-side patches
    # (capability-gated stock UI hiders), so we ship 0Harmony.dll
    # alongside. KSP's AssemblyLoader picks the highest-versioned
    # copy if another mod also ships it.
    mkdir -p "$root/Plugins"
    cp mod/Dragonglass.Hud/build/Dragonglass.Hud.dll       "$root/Plugins/"
    cp mod/Dragonglass.Hud/build/0Harmony.dll              "$root/Plugins/"

    # Runtime ESM bundles: svelte, three, threlte, instruments,
    # telemetry, hud — all built together so they share auto-chunked
    # internals (single Svelte runtime instance for the whole tree).
    # Land directly under UI/, where the sidecar serves them like any
    # other mod's UI directory (Dragonglass_Hud is just the mod whose
    # UI/ holds the runtime). The sidecar synthesizes the shell HTML
    # at request time; there's no static index.html on disk.
    mkdir -p "$root/UI"
    cp -R ui/runtime/dist/. "$root/UI/"

    cp LICENSE "$root/"
    cp release/THIRD_PARTY_NOTICES "$root/"

    mkdir -p release
    out="{{justfile_directory()}}/release/Dragonglass_Hud.zip"
    rm -f "$out"
    cd "$stage"
    case "$(uname -s)" in
        MINGW*|MSYS*|CYGWIN*)
            src_win=$(cygpath -w "$PWD/GameData")
            out_win=$(cygpath -w "$out")
            powershell.exe -NoProfile -Command "Compress-Archive -Path '$src_win' -DestinationPath '$out_win' -Force" >/dev/null
            ;;
        *)
            zip -qr "$out" GameData/
            ;;
    esac
    rm -rf "$stage"
    echo "Built → release/Dragonglass_Hud.zip"

# macOS arm64 sidecar + native plugin
dist-hud-darwin-arm64: native-build-darwin sidecar-bundle
    #!/usr/bin/env bash
    set -euo pipefail
    stage=$(mktemp -d)
    root="$stage/GameData/Dragonglass_Hud"

    # Native rendering plugin (must be in Plugins/ for Unity's DllImport loader)
    # Both the .bundle directory and flat .dylib — Mono tries both patterns.
    mkdir -p "$root/Plugins"
    rsync -a mod/native/darwin-universal/out/DgHudNative.bundle "$root/Plugins/"
    cp mod/native/darwin-universal/out/libDgHudNative.dylib "$root/Plugins/"

    # CEF sidecar (.app bundle with framework, helpers, signature)
    mkdir -p "$root/Sidecar"
    rsync -a crates/dg-sidecar/target/bundle/dg-sidecar.app "$root/Sidecar/"

    mkdir -p release
    rm -f "{{justfile_directory()}}/release/Dragonglass_Hud_darwin_arm64.zip"
    cd "$stage"
    zip -qry "{{justfile_directory()}}/release/Dragonglass_Hud_darwin_arm64.zip" GameData/
    rm -rf "$stage"
    echo "Built → release/Dragonglass_Hud_darwin_arm64.zip"

# Windows x64 sidecar + native plugin
dist-hud-windows-x64: native-build-windows sidecar-bundle-windows
    #!/usr/bin/env bash
    set -euo pipefail
    stage=$(mktemp -d)
    root="$stage/GameData/Dragonglass_Hud"

    # Native rendering plugin ships alongside the managed DLL in
    # Plugins/: Unity/Mono's PInvoke resolver on Windows uses its own
    # hardcoded search paths (KSP_x64_Data/Mono/, Plugins/) and ignores
    # Windows' SetDllDirectory override, so LoadLibrary preloads aren't
    # picked up. DgHudNative.dll carries a VS_VERSIONINFO resource
    # (set via winresource in crates/dg-hud-plugin-win/build.rs) so
    # KSP's UrlDir scanner doesn't throw on its FileVersion.
    # The Plugins/ dir is usually populated by dist-hud running
    # earlier in the `install` chain, but this recipe may also run
    # standalone — mkdir -p covers both cases.
    mkdir -p "$root/Plugins"
    cp mod/native/windows-x64/out/DgHudNative.dll "$root/Plugins/"

    # CEF sidecar bundle (dg-sidecar.exe + helper + libcef.dll + all
    # the other CEF runtime DLLs + locales/) goes under PluginData/:
    # KSP's UrlDir.Create skips any directory literally named
    # "PluginData" (alongside ".svn" and "zDeprecated"), hiding the
    # whole subtree from the scanner. Without this, libcef.dll's
    # "146.0.10+g..." FileVersion and vulkan-1.dll's "Vulkan Loader"
    # FileVersion halt GameDatabase loading at "Loading part upgrades".
    # SidecarHost.ResolveBinary knows the PluginData/ prefix.
    mkdir -p "$root/PluginData/Sidecar"
    cp -R target/bundle/windows-x64/. "$root/PluginData/Sidecar/"

    mkdir -p release
    out="{{justfile_directory()}}/release/Dragonglass_Hud_windows_x64.zip"
    rm -f "$out"
    # Use PowerShell's Compress-Archive — built into Windows 10+, no extra deps.
    # -Path expects a Windows path; convert via cygpath.
    stage_win=$(cygpath -w "$stage/GameData")
    out_win=$(cygpath -w "$out")
    powershell.exe -NoProfile -Command "Compress-Archive -Path '$stage_win' -DestinationPath '$out_win' -Force"
    rm -rf "$stage"
    echo "Built → release/Dragonglass_Hud_windows_x64.zip"

# Linux x64 sidecar + native plugin
dist-hud-linux-x64: native-build-linux sidecar-bundle-linux
    #!/usr/bin/env bash
    set -euo pipefail
    stage=$(mktemp -d)
    root="$stage/GameData/Dragonglass_Hud"

    # Native rendering plugin ships alongside the managed DLL in Plugins/
    # so Mono's [DllImport("DgHudNative")] resolves libDgHudNative.so.
    mkdir -p "$root/Plugins"
    cp mod/native/linux-x64/out/libDgHudNative.so "$root/Plugins/"

    # CEF sidecar bundle goes under PluginData/Sidecar/ so KSP's UrlDir
    # scanner skips the entire subtree. SidecarHost.ResolveBinary expects
    # PluginData/Sidecar/dg-sidecar on Linux.
    mkdir -p "$root/PluginData/Sidecar"
    cp -R target/bundle/linux-x64/. "$root/PluginData/Sidecar/"

    mkdir -p release
    out="{{justfile_directory()}}/release/Dragonglass_Hud_linux_x64.zip"
    rm -f "$out"
    cd "$stage"
    zip -qr "$out" GameData/
    rm -rf "$stage"
    echo "Built → release/Dragonglass_Hud_linux_x64.zip"

# Build all release zips
dist: dist-telemetry dist-hud dist-hud-darwin-arm64
    #!/usr/bin/env bash
    echo "Release artifacts:"
    ls -lh release/*.zip

# --- Install into KSP ---

# Build and install into a KSP directory. Detects platform automatically.
#   just install ~/KSP_osx
#   just install ~/Documents/KSP_win64
install ksp_path: dist-telemetry dist-hud
    #!/usr/bin/env bash
    set -euo pipefail
    ksp="{{ksp_path}}"

    if [ ! -d "$ksp" ]; then
        echo "error: KSP directory not found: $ksp" >&2
        exit 1
    fi

    # Build the platform-specific sidecar/native zip on demand.
    os="$(uname -s)"
    case "$os" in
        Darwin)                   just dist-hud-darwin-arm64 ;;
        Linux)                    just dist-hud-linux-x64 ;;
        MINGW*|MSYS*|CYGWIN*)     just dist-hud-windows-x64 ;;
        *)                        echo "error: no dist recipe for $os" >&2; exit 1 ;;
    esac

    # Clean previous install
    rm -rf "$ksp/GameData/Dragonglass_Telemetry"
    rm -rf "$ksp/GameData/Dragonglass_Hud"

    # Pick an extractor that matches the archive format. On Windows the
    # zips are produced by PowerShell's Compress-Archive (backslash
    # separators make `unzip` warn + exit 1 under set -e); use
    # Expand-Archive for symmetry. On mac/linux keep plain unzip.
    extract() {
        case "$os" in
            MINGW*|MSYS*|CYGWIN*)
                src_win=$(cygpath -w "$1")
                dst_win=$(cygpath -w "$2")
                powershell.exe -NoProfile -Command "Expand-Archive -Path '$src_win' -DestinationPath '$dst_win' -Force" >/dev/null
                ;;
            *)
                unzip -qo "$1" -d "$2"
                ;;
        esac
    }

    # Unpack universal packages
    for zip in \
        release/Dragonglass_Telemetry.zip \
        release/Dragonglass_Hud.zip \
    ; do
        extract "$zip" "$ksp"
    done

    # Platform-specific sidecar + native plugin
    os="$(uname -s)"
    arch="$(uname -m)"
    case "${os}_${arch}" in
        Darwin_arm64)                       zip="release/Dragonglass_Hud_darwin_arm64.zip"; use_ditto=1 ;;
        Linux_x86_64)                       zip="release/Dragonglass_Hud_linux_x64.zip"; use_ditto=0 ;;
        MINGW*_x86_64|MSYS*_x86_64|CYGWIN*_x86_64) zip="release/Dragonglass_Hud_windows_x64.zip"; use_ditto=0 ;;
        *)             echo "error: no sidecar package for ${os}_${arch}" >&2; exit 1 ;;
    esac

    if [ -f "$zip" ]; then
        if [ "$use_ditto" = 1 ]; then
            # macOS: ditto preserves symlinks + resource forks from the zip.
            ditto -x -k "$zip" "$ksp"
        else
            # Windows/Linux: use extract() helper defined above.
            extract "$zip" "$ksp"
        fi
    else
        echo "error: $zip not found — run 'just dist' first" >&2
        exit 1
    fi

    echo "Installed → $ksp/GameData/Dragonglass_{Telemetry,Hud}"

# Install only the managed plugins (Telemetry + Hud + Harmony): no UI
# bundle, native plugin or sidecar. This is all a headless KSP
# (-batchmode -nographics, e.g. a Linux test box) can use — the HUD
# detects that it can't render and stays inert (HudRuntime) while
# telemetry and the managed API keep working. Also the only install
# path on hosts we don't build a sidecar for.
#   just install-headless ~/games/KSP
install-headless ksp_path: (mod-build "Release")
    #!/usr/bin/env bash
    set -euo pipefail
    ksp="{{ksp_path}}"
    if [ ! -d "$ksp/GameData" ]; then
        echo "error: KSP GameData directory not found: $ksp/GameData" >&2
        exit 1
    fi
    rm -rf "$ksp/GameData/Dragonglass_Telemetry" "$ksp/GameData/Dragonglass_Hud"
    mkdir -p "$ksp/GameData/Dragonglass_Telemetry/Plugins" "$ksp/GameData/Dragonglass_Hud/Plugins"
    cp mod/Dragonglass.Telemetry/build/Dragonglass.Telemetry.dll "$ksp/GameData/Dragonglass_Telemetry/Plugins/"
    cp mod/Dragonglass.Hud/build/Dragonglass.Hud.dll             "$ksp/GameData/Dragonglass_Hud/Plugins/"
    cp mod/Dragonglass.Hud/build/0Harmony.dll                    "$ksp/GameData/Dragonglass_Hud/Plugins/"
    cp LICENSE "$ksp/GameData/Dragonglass_Telemetry/"
    cp LICENSE "$ksp/GameData/Dragonglass_Hud/"
    echo "Installed (managed only) → $ksp/GameData/Dragonglass_{Telemetry,Hud}"

# --- All ---

build: ui-build sidecar-bundle mod-build native-build-darwin

check: ui-typecheck sidecar-check
    cd mod && dotnet build --no-restore
