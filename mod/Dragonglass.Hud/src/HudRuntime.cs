// Decides, once per process, whether the HUD pipeline can run at all.
//
// The HUD needs three things: a real graphics device to composite
// into, a window to show it in, and the DgHudNative plugin to blit
// CEF's shared surface. When any of them is missing — KSP started
// with -batchmode / -nographics for automated tests, an unsupported
// graphics API, or an install without the native plugin for this
// platform — the HUD is *inactive* for the whole session:
//
//   • SidecarHost never spawns CEF; NavigateTo returns false.
//   • DragonglassHudAddon and PortraitCapture disable themselves in
//     Awake, so no overlay canvas, no shm polling, no input
//     forwarding, no per-frame work.
//   • Every NativeBridge entry point is a no-op returning its
//     "nothing there" value; DgHudNative is never P/Invoked.
//
// The managed API other mods build against keeps working: calls
// into SidecarHost and NativeBridge succeed and do nothing, and
// Dragonglass.Telemetry (a separate assembly with no dependency on
// rendering) runs exactly as it does with a HUD — topics, ops,
// capabilities and the WebSocket server all stay up, so a test can
// still attach a client on ws://127.0.0.1:8787/.
//
// Everything that touches the native plugin or the sidecar asks
// HudRuntime.Active instead of discovering the problem itself by
// catching DllNotFoundException at the call site.

using System;
using UnityEngine;
using UnityEngine.Rendering;

namespace Dragonglass.Hud
{
    public static class HudRuntime
    {
        private const string LogPrefix = "[Dragonglass/Hud] ";

        /// <summary>
        /// Set to a non-empty value other than "0" to force the
        /// inactive mode on a machine that could otherwise run the
        /// HUD. Lets the headless path be exercised with a real
        /// graphics device.
        /// </summary>
        public const string ForceHeadlessEnvVar = "DRAGONGLASS_HEADLESS";

        private static bool _decided;
        private static bool _active;
        private static string _inactiveReason;
        private static int _backend;

        /// <summary>
        /// True when the overlay, native plugin and sidecar are in
        /// use this session. Fixed after the first read. Main thread
        /// only (the first read queries Unity).
        /// </summary>
        public static bool Active
        {
            get { EnsureDecided(); return _active; }
        }

        /// <summary>Why the HUD is inactive, or null when it is active.</summary>
        public static string InactiveReason
        {
            get { EnsureDecided(); return _inactiveReason; }
        }

        /// <summary>
        /// Native backend tag reported by the plugin (see
        /// <see cref="NativeBridge.BackendName"/>); 0 when inactive.
        /// </summary>
        public static int Backend
        {
            get { EnsureDecided(); return _backend; }
        }

        /// <summary>
        /// Make the decision now if it hasn't been made. Called by
        /// SidecarBootstrap at Startup.Instantly so the one log line
        /// lands at the top of KSP.log; any earlier caller of
        /// <see cref="Active"/> triggers the same path.
        /// </summary>
        internal static void EnsureDecided()
        {
            if (_decided) return;
            _decided = true;

            bool expected;
            _inactiveReason = Decide(out _backend, out expected);
            _active = _inactiveReason == null;
            if (_active)
            {
                Debug.Log(LogPrefix + "HUD active [" + NativeBridge.BackendName(_backend) + "]");
                return;
            }

            string line = LogPrefix + "HUD disabled: " + _inactiveReason +
                ". Overlay, native plugin and CEF sidecar are inert for this session;" +
                " telemetry is unaffected.";
            // Headless runs are a supported configuration, not a
            // fault. A graphical session that can't bring the HUD up
            // is a broken install and should read as one.
            if (expected) Debug.Log(line);
            else Debug.LogError(line);
        }

        /// <summary>
        /// Returns null if the HUD can run, otherwise the reason it
        /// can't. <paramref name="expected"/> is true when the reason
        /// is a deliberate headless configuration.
        /// </summary>
        private static string Decide(out int backend, out bool expected)
        {
            backend = 0;
            expected = true;

            string force = Environment.GetEnvironmentVariable(ForceHeadlessEnvVar);
            if (!string.IsNullOrEmpty(force) && force != "0")
            {
                return ForceHeadlessEnvVar + "=" + force + " is set";
            }

            GraphicsDeviceType device = SystemInfo.graphicsDeviceType;
            if (device == GraphicsDeviceType.Null)
            {
                return "no graphics device (Null backend; KSP was started with -nographics)";
            }
            if (Application.isBatchMode)
            {
                return "KSP is running in batch mode (no window to composite into)";
            }

            expected = false;
            string probeError;
            if (!NativeBridge.TryProbe(device, out probeError, out backend))
            {
                backend = 0;
                return probeError;
            }
            return null;
        }
    }
}
