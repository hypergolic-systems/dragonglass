/**
 * Active scene → UI-module override map.
 *
 * Mostly stable: mods publish their entries at startup via
 * `setOverride` / `clearOverride`. Hud.svelte uses this dict to look
 * up which module to dynamic-import for the current effective scene.
 *
 * Keys are KSP scene names (`FLIGHT`, `EDITOR`, `MAINMENU`,
 * `SPACECENTER`, `TRACKSTATION`) or arbitrary virtual scene ids
 * defined by the publishing mod. Values are module specifiers that
 * resolve via the sidecar's import map.
 */
export interface SceneMapData {
  overrides: Readonly<Record<string, string>>;
}

/**
 * Active virtual scene — a mod-defined route id that supersedes the
 * KSP scene. `""` means "no override; fall back to the KSP scene".
 */
export interface VirtualSceneData {
  virtualScene: string;
}
