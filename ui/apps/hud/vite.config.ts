import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// Two consumers:
//   - `npm run dev` — SPA dev server.
//   - `npm run build` — self-contained static bundle for the demo
//     site. Output goes to apps/hud/dist.
//
// In KSP this app is loaded a different way: the runtime package
// (ui/runtime) bundles `@dragonglass/hud` alongside svelte / instruments
// / telemetry as a shared-chunk multi-entry library, so everything
// under the sidecar's import map shares one Svelte runtime instance.
export default defineConfig({
  plugins: [svelte()],
  base: './',
});
