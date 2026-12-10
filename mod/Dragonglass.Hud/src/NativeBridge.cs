// P/Invoke wrapper for the DgHudNative native plugin.
//
// Resolved by Unity's native plugin loader at first DllImport call,
// which is HudRuntime's startup probe. When that probe fails, or is
// skipped because KSP is headless, every method here is a no-op for
// the rest of the session — see HudRuntime.cs.
// On macOS the plugin lives at GameData/Dragonglass_Hud/Plugins/
// DgHudNative.bundle as a proper bundle directory, with a flat
// libDgHudNative.dylib sibling for Mono loaders that prefer the
// plain dylib pattern. On Windows it's DgHudNative.dll in the same
// Plugins/ dir — carrying a VS_VERSIONINFO resource so KSP's
// UrlDir scanner can parse FileVersion without tripping.
//
// The zero-copy design has Unity own the destination texture:
//
//   1. C# creates a Texture2D (BGRA32 on D3D11, RGBA32 on GL/Metal —
//      see OverlayCanvas for the format-group requirement).
//   2. C# passes `texture.GetNativeTexturePtr()` to the plugin via
//      `SetTargetTexture`. On OpenGL Core this is a GLuint texture
//      name; on Metal an `id<MTLTexture>` pointer; on D3D11 an
//      `ID3D11Texture2D*`.
//   3. Each Update() C# calls `UpdatePending(id, gen)` to publish
//      the latest sidecar canvas identity and
//      `GL.IssuePluginEvent(renderEventFunc, 0)` to request a
//      render-thread blit.
//   4. Inside the render event, the plugin opens the sidecar's
//      shared canvas (IOSurface on mac, named D3D11 NT handle on
//      Windows) and copies it into Unity's destination texture. No
//      CPU round trip.

using System;
using System.Runtime.InteropServices;
using UnityEngine;

namespace Dragonglass.Hud
{
    public static class NativeBridge
    {
        // On Windows this resolves to Dragonglass_Hud/Plugins/
        // DgHudNative.dll (same dir as the managed DLL — the only
        // location Unity/Mono's PInvoke resolver reliably checks
        // under KSP 1.12.5; LoadLibrary preloads + SetDllDirectory
        // aren't honored). The DLL carries a winresource-generated
        // VS_VERSIONINFO so KSP's UrlDir scanner can parse its
        // FileVersion without halting at "Loading part upgrades".
        // macOS loads DgHudNative.bundle / libDgHudNative.dylib from
        // the same Plugins/ dir; the .dll extension filter means KSP
        // doesn't try to scan those as managed assemblies.
        private const string Lib = "DgHudNative";

        // Raw P/Invoke declarations. Nothing outside this file calls
        // them: the public methods below have the same names and
        // signatures and forward here only while HudRuntime.Active,
        // so a session without the native plugin (headless KSP, or a
        // platform we don't ship it for) never asks Mono to resolve
        // DgHudNative at all. TryProbe is the one deliberate
        // exception — it is how HudRuntime finds out.
        private static class Native
        {
            [DllImport(Lib)]
            internal static extern int DgHudNative_IsReady();

            [DllImport(Lib)]
            internal static extern int DgHudNative_GetBackend();

            [DllImport(Lib)]
            internal static extern void DgHudNative_SetBackend(int backend);

            [DllImport(Lib)]
            internal static extern void DgHudNative_SetTargetTexture(
                IntPtr nativeTex, int width, int height);

            [DllImport(Lib)]
            internal static extern int DgHudNative_GetSourceSize(
                uint ioSurfaceId, out uint width, out uint height);

            [DllImport(Lib)]
            internal static extern void DgHudNative_UpdatePending(
                uint ioSurfaceId, uint ioSurfaceGen);

            [DllImport(Lib)]
            internal static extern void DgHudNative_PushStreamFrame(
                uint idHash, int width, int height, IntPtr rgbaBytes);

            [DllImport(Lib)]
            internal static extern void DgHudNative_RemoveStream(uint idHash);

            [DllImport(Lib)]
            internal static extern uint DgHudNative_RegisterTestStream(
                int width, int height);

            [DllImport(Lib)]
            internal static extern IntPtr DgHudNative_GetRenderEventFunc();

            [DllImport(Lib)]
            internal static extern void DgHudNative_GetStats(
                out ulong blits, out ulong errors, out ulong cacheMisses);

            [DllImport(Lib)]
            internal static extern void DgHudNative_GetErrorBreakdown(
                out ulong noCtx, out ulong iosurfaceLookup,
                out ulong cglTexImage, out ulong fboIncomplete,
                out ulong noDest);

            [DllImport(Lib)]
            internal static extern float DgHudNative_GetBackingScale();

            [DllImport(Lib)]
            internal static extern int DgHudNative_SamplePixel(
                uint ioSurfaceId, int x, int y, out uint outBgra);

            [DllImport(Lib)]
            internal static extern void DgHudNative_GetLastError(
                [Out] System.Text.StringBuilder buf, int bufLen);
        }

        /// <summary>Returns 1 if the native plugin's Unity load ran
        /// successfully and a supported graphics backend was detected.</summary>
        public static int DgHudNative_IsReady()
        {
            if (!HudRuntime.Active) return 0;
            return Native.DgHudNative_IsReady();
        }

        /// <summary>Backend tag: 0 unknown, 1 OpenGL Core, 2 Metal.</summary>
        public static int DgHudNative_GetBackend()
        {
            if (!HudRuntime.Active) return 0;
            return Native.DgHudNative_GetBackend();
        }

        /// <summary>Tell the plugin which graphics backend Unity is
        /// running. 1=OpenGLCore, 2=Metal. Required because Unity
        /// doesn't invoke UnityPluginLoad on pure DllImport plugins,
        /// so the native side can't query IUnityGraphics directly.</summary>
        public static void DgHudNative_SetBackend(int backend)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_SetBackend(backend);
        }

        /// <summary>Register the Unity-owned destination texture.
        /// <paramref name="nativeTex"/> is the value returned by
        /// <c>Texture2D.GetNativeTexturePtr()</c>.</summary>
        public static void DgHudNative_SetTargetTexture(
            IntPtr nativeTex, int width, int height)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_SetTargetTexture(nativeTex, width, height);
        }

        /// <summary>Query the dimensions of the source IOSurface the
        /// plugin would blit from if it received <paramref name="ioSurfaceId"/>.
        /// Used after a generation roll to detect a sidecar resize before
        /// rebinding the destination texture. Returns 1 on success, 0 on
        /// miss (id=0 or surface no longer exists).</summary>
        public static int DgHudNative_GetSourceSize(
            uint ioSurfaceId, out uint width, out uint height)
        {
            if (!HudRuntime.Active)
            {
                width = 0;
                height = 0;
                return 0;
            }
            return Native.DgHudNative_GetSourceSize(ioSurfaceId, out width, out height);
        }

        /// <summary>Publish the latest (IOSurfaceID, generation) pair.
        /// Cheap atomic store; real work happens inside the render event.</summary>
        public static void DgHudNative_UpdatePending(
            uint ioSurfaceId, uint ioSurfaceGen)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_UpdatePending(ioSurfaceId, ioSurfaceGen);
        }

        /// <summary>
        /// Upload (or replace) the bytes for a punch-through stream
        /// texture. <paramref name="rgbaBytes"/> points to
        /// <c>width*height*4</c> bytes in RGBA8 (the default
        /// <c>Texture2D(w, h, RGBA32)</c> / <c>AsyncGPUReadback</c>
        /// byte order). The plugin defers the GL upload to the next
        /// render event.
        /// </summary>
        public static void DgHudNative_PushStreamFrame(
            uint idHash, int width, int height, IntPtr rgbaBytes)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_PushStreamFrame(idHash, width, height, rgbaBytes);
        }

        /// <summary>
        /// Drop a previously-registered stream. The compositor stops
        /// drawing it from the next render event onward.
        /// </summary>
        public static void DgHudNative_RemoveStream(uint idHash)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_RemoveStream(idHash);
        }

        /// <summary>
        /// Register a built-in checkerboard test stream under the
        /// well-known id "test" (FNV-1a hashed). Intended for verifying
        /// the chroma-key pipeline end-to-end before real portraits
        /// are wired up — mount a <c>&lt;PunchThrough id="test"&gt;</c>
        /// and the checkerboard appears under the chroma fill.
        /// </summary>
        public static uint DgHudNative_RegisterTestStream(
            int width, int height)
        {
            if (!HudRuntime.Active) return 0;
            return Native.DgHudNative_RegisterTestStream(width, height);
        }

        /// <summary>Fetch the render-event function pointer for
        /// <c>GL.IssuePluginEvent</c>.</summary>
        public static IntPtr DgHudNative_GetRenderEventFunc()
        {
            if (!HudRuntime.Active) return IntPtr.Zero;
            return Native.DgHudNative_GetRenderEventFunc();
        }

        /// <summary>Diagnostic counters. Useful once per second in the
        /// fps reporter to see whether blits are actually advancing.</summary>
        public static void DgHudNative_GetStats(
            out ulong blits, out ulong errors, out ulong cacheMisses)
        {
            if (!HudRuntime.Active)
            {
                blits = 0;
                errors = 0;
                cacheMisses = 0;
                return;
            }
            Native.DgHudNative_GetStats(out blits, out errors, out cacheMisses);
        }

        /// <summary>Per-branch error counters so we can pinpoint which
        /// step of the GL blit path is failing when errors are non-zero.</summary>
        public static void DgHudNative_GetErrorBreakdown(
            out ulong noCtx, out ulong iosurfaceLookup,
            out ulong cglTexImage, out ulong fboIncomplete,
            out ulong noDest)
        {
            if (!HudRuntime.Active)
            {
                noCtx = 0;
                iosurfaceLookup = 0;
                cglTexImage = 0;
                fboIncomplete = 0;
                noDest = 0;
                return;
            }
            Native.DgHudNative_GetErrorBreakdown(
                out noCtx, out iosurfaceLookup,
                out cglTexImage, out fboIncomplete, out noDest);
        }

        /// <summary>Backing scale factor of KSP's NSWindow (typically
        /// 1.0 or 2.0 on macOS). Returns 0.0 if unavailable — caller
        /// falls back to <c>Screen.dpi</c>. Maps 1:1 to the browser's
        /// <c>window.devicePixelRatio</c> / CEF's
        /// <c>device_scale_factor</c>.</summary>
        public static float DgHudNative_GetBackingScale()
        {
            if (!HudRuntime.Active) return 0.0f;
            return Native.DgHudNative_GetBackingScale();
        }

        /// <summary>Read a single BGRA pixel from a globally-lookupable
        /// IOSurface via IOSurfaceLock. Used by the latency probe to
        /// sample the marker rect from the canvas IOSurface — the
        /// shm payload is stale under the zero-copy pipeline.
        /// Returns 1 on success, 0 on failure.</summary>
        public static int DgHudNative_SamplePixel(
            uint ioSurfaceId, int x, int y, out uint outBgra)
        {
            if (!HudRuntime.Active)
            {
                outBgra = 0;
                return 0;
            }
            return Native.DgHudNative_SamplePixel(ioSurfaceId, x, y, out outBgra);
        }

        /// <summary>Fetch the last error message the native plugin
        /// recorded via set_last_error. Used after StartSidecar and
        /// other calls return non-zero to get a human-readable
        /// explanation into KSP.log.</summary>
        public static void DgHudNative_GetLastError(
            System.Text.StringBuilder buf, int bufLen)
        {
            if (!HudRuntime.Active) return;
            Native.DgHudNative_GetLastError(buf, bufLen);
        }

        public static string GetLastError()
        {
            var sb = new System.Text.StringBuilder(512);
            if (!HudRuntime.Active) return sb.ToString();
            try
            {
                Native.DgHudNative_GetLastError(sb, sb.Capacity);
            }
            catch (System.Exception) { }
            return sb.ToString();
        }

        /// <summary>
        /// Ask the native plugin whether the zero-copy path can run on
        /// <paramref name="deviceType"/>. A missing or mismatched
        /// plugin comes back as false with <paramref name="error"/>
        /// set, never as an exception. <see cref="HudRuntime"/> calls
        /// this once at startup and everything else reads
        /// <see cref="HudRuntime.Active"/>; callers shouldn't need to
        /// probe again.
        /// </summary>
        public static bool TryProbe(
            UnityEngine.Rendering.GraphicsDeviceType deviceType,
            out string error, out int backend)
        {
            error = null;
            backend = 0;
            int b = 0;
            switch (deviceType)
            {
                case UnityEngine.Rendering.GraphicsDeviceType.OpenGLCore:   b = 1; break;
                case UnityEngine.Rendering.GraphicsDeviceType.Metal:        b = 2; break;
                case UnityEngine.Rendering.GraphicsDeviceType.Direct3D11:   b = 3; break;
                default:
                    error = "unsupported graphics backend: " + deviceType;
                    return false;
            }
            try
            {
                Native.DgHudNative_SetBackend(b);
                if (Native.DgHudNative_IsReady() != 1)
                {
                    error = "plugin loaded but IsReady=0 after SetBackend(" + b + ")";
                    return false;
                }
                backend = Native.DgHudNative_GetBackend();
                return true;
            }
            catch (DllNotFoundException e)
            {
                error = "native bundle not found: " + e.Message;
                return false;
            }
            catch (EntryPointNotFoundException e)
            {
                error = "native entry point missing: " + e.Message;
                return false;
            }
            catch (Exception e)
            {
                error = "native probe threw " + e.GetType().Name + ": " + e.Message;
                return false;
            }
        }

        public static string BackendName(int backend)
        {
            switch (backend)
            {
                case 1: return "OpenGLCore";
                case 2: return "Metal";
                case 3: return "Direct3D11";
                default: return "Unknown(" + backend + ")";
            }
        }
    }
}
