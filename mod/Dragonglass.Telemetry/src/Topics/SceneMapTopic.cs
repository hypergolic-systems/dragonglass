// The scene → UI-module override map. Mostly static: mods publish
// their entries at startup and rarely mutate them. Pair with
// VirtualSceneTopic, which carries the frequently-changing active
// virtual scene id.
//
// Dragonglass itself ships no overrides — installing DG alone leaves
// this dict empty and the Hud shell renders nothing.
//
// Wire format (plain JSON object, not positional):
//   data: { [sceneId: string]: moduleSpecifier }
//     sceneId   : KSP scene name ("FLIGHT", "EDITOR", ...) or a
//                 mod-defined virtual scene id ("RND", ...).
//     specifier : must resolve via the sidecar's import map
//                 ("@mymod/flight-hud" or "/MyMod/flight-hud.js").
//
// Ops (client → server):
//   setOverride(scene: string, spec: string)
//   clearOverride(scene: string)
//
// Public C# API (call from Harmony patches / Awake() without a WS
// round-trip):
//   SceneMapTopic.Instance?.SetOverride("FLIGHT", "@mymod/flight");

using System.Collections.Generic;
using System.Text;
using Dragonglass.Telemetry.Util;
using UnityEngine;

namespace Dragonglass.Telemetry.Topics
{
    public sealed class SceneMapTopic : Topic
    {
        public override string Name { get { return "sceneMap"; } }

        public static SceneMapTopic Instance { get; private set; }

        private readonly Dictionary<string, string> _overrides = new Dictionary<string, string>();
        public IReadOnlyDictionary<string, string> Overrides { get { return _overrides; } }

        public void SetOverride(string scene, string spec)
        {
            if (string.IsNullOrEmpty(scene) || string.IsNullOrEmpty(spec)) return;
            string existing;
            if (_overrides.TryGetValue(scene, out existing) && existing == spec) return;
            _overrides[scene] = spec;
            MarkDirty();
        }

        public void ClearOverride(string scene)
        {
            if (string.IsNullOrEmpty(scene)) return;
            if (_overrides.Remove(scene)) MarkDirty();
        }

        protected override void OnEnable()
        {
            base.OnEnable();
            Instance = this;
        }

        protected override void OnDisable()
        {
            if (Instance == this) Instance = null;
            base.OnDisable();
        }

        public override void HandleOp(string op, List<object> args)
        {
            switch (op)
            {
                case "setOverride":
                    if (args.Count == 2 && args[0] is string s0 && args[1] is string s1)
                        SetOverride(s0, s1);
                    else
                        Debug.LogWarning("[Dragonglass/Telemetry] SceneMapTopic.setOverride: expected [string, string]");
                    break;
                case "clearOverride":
                    if (args.Count == 1 && args[0] is string s2)
                        ClearOverride(s2);
                    else
                        Debug.LogWarning("[Dragonglass/Telemetry] SceneMapTopic.clearOverride: expected [string]");
                    break;
                default:
                    base.HandleOp(op, args);
                    break;
            }
        }

        public override void WriteData(StringBuilder sb)
        {
            sb.Append('{');
            bool first = true;
            foreach (KeyValuePair<string, string> kv in _overrides)
            {
                if (!first) sb.Append(',');
                first = false;
                Json.WriteString(sb, kv.Key);
                sb.Append(':');
                Json.WriteString(sb, kv.Value);
            }
            sb.Append('}');
        }
    }
}
