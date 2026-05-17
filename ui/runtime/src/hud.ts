// Side-effect import: hud's main.ts mounts <Hud> into #app at the
// top level. By bringing hud into the runtime build alongside
// svelte/instruments/telemetry, Vite's auto-chunking puts svelte and
// telemetry into shared chunks — so hud's tree, runtime entries,
// and any third-party mod that imports from the runtime all share a
// single Svelte runtime instance.
import '@dragonglass/hud';
