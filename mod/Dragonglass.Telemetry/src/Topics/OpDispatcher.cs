// Inbound op dispatcher.
//
// Client → mod wire format:
//   {"topic":"<name>","op":"<method>","args":[...primitives...]}
//
// Fire-and-forget — no response, no id. Parse errors and unknown
// topics/ops are logged + discarded; the transport stays up.
//
// Threading. `WebSocketServer.TextReceived` fires on the connection's
// reader thread. We parse there (cheap + isolated from KSP state) and
// enqueue the result on a `ConcurrentQueue`. `Drain()` runs on Unity's
// main thread from `TelemetryAddon.Update`, where handlers may freely
// touch FlightGlobals / Vessel / action groups.

using System;
using System.Collections.Concurrent;
using System.Collections.Generic;
using Dragonglass.Telemetry.Util;
using Dragonglass.Telemetry.WebSocket;
using UnityEngine;

namespace Dragonglass.Telemetry.Topics
{
    internal sealed class OpDispatcher
    {
        private const string LogPrefix = "[Dragonglass/Telemetry] ";

        private readonly TopicRegistry _registry;
        private readonly ConcurrentQueue<Envelope> _queue = new ConcurrentQueue<Envelope>();

        private struct Envelope
        {
            public string Topic;
            public string Op;
            public List<object> Args;
            // Monotonically-increasing client-side sequence number on
            // every frame. Used by the connection to drop any duplicate
            // or out-of-order arrival before the op reaches a Topic —
            // see `WebSocketConnection.TryAdvanceInboundSeq`.
            public long Seq;
        }

        public OpDispatcher(TopicRegistry registry, WebSocketServer server)
        {
            _registry = registry;
            server.TextReceived += OnText;
        }

        // Reader thread.
        private void OnText(WebSocketConnection conn, string text)
        {
            if (!TryParseEnvelope(text, out Envelope env))
            {
                Debug.LogWarning(LogPrefix + "dropping malformed op frame from " +
                                 conn.Remote + ": " + Truncate(text, 120));
                return;
            }
            // Protocol-level dedup. Every frame carries a monotonically
            // increasing seq from the client; the connection rejects
            // any non-monotonic arrival before the op reaches a Topic.
            // Defence in depth — a misbehaving client (e.g. mounting
            // a UI surface twice and attaching duplicate input
            // listeners) won't silently double-fire side-effecting ops
            // like pickPart / swapHeldPart from a single user action.
            if (!conn.TryAdvanceInboundSeq(env.Seq))
            {
                return;
            }
            _queue.Enqueue(env);
        }

        // Main thread.
        public void Drain()
        {
            while (_queue.TryDequeue(out Envelope env))
            {
                // Transport-level reserved ops. `subscribe` /
                // `unsubscribe` aren't routed to any Topic — they're
                // signals driven by the client's first-subscriber /
                // last-subscriber transitions on the named topic, so
                // fan them out through SubscriptionBus for dedicated
                // listeners (PartSubscriptionManager, etc.) to handle.
                if (env.Op == "subscribe")
                {
                    SubscriptionBus.RaiseSubscribe(env.Topic);
                    continue;
                }
                if (env.Op == "unsubscribe")
                {
                    SubscriptionBus.RaiseUnsubscribe(env.Topic);
                    continue;
                }
                Topic topic = _registry.GetByName(env.Topic);
                if (topic == null)
                {
                    // The topic isn't registered — but the op presupposes a
                    // dispatch target, so give subscription managers a chance
                    // to attach the Topic Behaviour now (same path a wire
                    // `subscribe` would take). Lets clients fire one-shot
                    // ops at per-part / per-vessel topics they're not
                    // actively streaming. The Topic stays attached after
                    // dispatch; if no one ever subscribes on the wire the
                    // broadcaster filters its frames out, so the cost is
                    // a single dormant Behaviour on the part GameObject.
                    SubscriptionBus.RaiseSubscribe(env.Topic);
                    topic = _registry.GetByName(env.Topic);
                    if (topic == null)
                    {
                        Debug.LogWarning(LogPrefix + "unknown topic '" + env.Topic + "'");
                        continue;
                    }
                }
                try
                {
                    topic.HandleOp(env.Op, env.Args);
                }
                catch (Exception e)
                {
                    Debug.LogWarning(LogPrefix + "HandleOp " + env.Topic + "/" +
                                     env.Op + " threw: " + e);
                }
            }
        }

        private static bool TryParseEnvelope(string text, out Envelope env)
        {
            env = default;
            if (!(Json.Parse(text) is Dictionary<string, object> root)) return false;
            if (!(root.TryGetValue("topic", out object t) && t is string topic)) return false;
            if (!(root.TryGetValue("op", out object o) && o is string op)) return false;
            // `args` is optional; absent == empty.
            List<object> args = null;
            if (root.TryGetValue("args", out object a))
            {
                args = a as List<object>;
                if (args == null) return false;
            }
            // `seq` is required for monotonic dedup; clients without it
            // get a default 0 which fails after the first frame on a
            // connection. The DG JS client always emits a positive,
            // increasing seq — older clients should upgrade.
            long seq = 0;
            if (root.TryGetValue("seq", out object s))
            {
                if (s is double sd) seq = (long)sd;
                else if (s is long sl) seq = sl;
                else if (s is int si) seq = si;
            }
            env.Topic = topic;
            env.Op = op;
            env.Args = args ?? new List<object>();
            env.Seq = seq;
            return true;
        }

        private static string Truncate(string s, int max)
        {
            if (s == null) return "<null>";
            return s.Length <= max ? s : s.Substring(0, max) + "…";
        }
    }
}
