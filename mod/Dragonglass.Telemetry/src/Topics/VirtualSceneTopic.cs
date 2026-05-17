// The active virtual scene — a mod-defined route id that supersedes
// the KSP scene in DG's Hud shell. Changes whenever a mod navigates
// the player into or out of a custom view (e.g. Harmony patch on the
// R&D building click → SetVirtualScene("RND")).
//
// Paired with SceneMapTopic, which carries the rarely-changing
// sceneId → module-specifier mapping. Keeping the two split avoids
// re-shipping the override dict every time the route changes.
//
// Wire format (positional array):
//   data: [virtualScene]
//     virtualScene  : non-empty string supersedes the KSP scene in
//                     the DG Hud router. "" means "no override".
//
// Ops (client → server):
//   setVirtualScene(name: string)   — "" to clear
//
// Public C# API:
//   VirtualSceneTopic.Instance?.SetVirtualScene("RND");

using System.Collections.Generic;
using System.Text;
using Dragonglass.Telemetry.Util;
using UnityEngine;

namespace Dragonglass.Telemetry.Topics
{
    public sealed class VirtualSceneTopic : Topic
    {
        public override string Name { get { return "virtualScene"; } }

        public static VirtualSceneTopic Instance { get; private set; }

        private string _virtualScene = "";
        public string VirtualScene
        {
            get { return _virtualScene; }
            set
            {
                string v = value ?? "";
                if (_virtualScene != v) { _virtualScene = v; MarkDirty(); }
            }
        }

        public void SetVirtualScene(string name) { VirtualScene = name; }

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
                case "setVirtualScene":
                    if (args.Count == 1 && args[0] is string vs)
                        VirtualScene = vs;
                    else if (args.Count == 1 && args[0] == null)
                        VirtualScene = "";
                    else
                        Debug.LogWarning("[Dragonglass/Telemetry] VirtualSceneTopic.setVirtualScene: expected [string]");
                    break;
                default:
                    base.HandleOp(op, args);
                    break;
            }
        }

        public override void WriteData(StringBuilder sb)
        {
            sb.Append('[');
            Json.WriteString(sb, _virtualScene);
            sb.Append(']');
        }
    }
}
