/**
 * Operations invocable on the `sceneMap` topic.
 *
 * Mostly-static override map: mods publish their entries at startup
 * via SetOverride()` from C# or these ops from JS, then leave them
 * alone. The active route override lives in a separate
 * `virtualScene` topic — see `VirtualSceneOps`.
 */
export interface SceneMapOps {
  setOverride(scene: string, spec: string): void;
  clearOverride(scene: string): void;
}

/**
 * Operations invocable on the `virtualScene` topic.
 *
 * Passing `""` clears the override and falls the router back to the
 * KSP scene.
 */
export interface VirtualSceneOps {
  setVirtualScene(name: string): void;
}
