import { getKsp } from './context';
import { SceneMapTopic, VirtualSceneTopic } from '../core/topics';
import { decodeSceneMap, decodeVirtualScene } from '../dragonglass/decoders';
import type { SceneMapData, VirtualSceneData } from '../core/scene-map-data';

/**
 * Subscribe to the `sceneMap` topic — the mostly-static map of
 * sceneId → module specifier. Hud.svelte reads this dict to look up
 * which module to dynamic-import for the current effective scene.
 *
 * Must be called during component initialization (needs Svelte context).
 */
export function useSceneMap(): SceneMapData {
  const telemetry = getKsp();
  let data = $state<SceneMapData>({ overrides: {} });

  $effect(() => {
    return telemetry.subscribe(SceneMapTopic, (raw) => {
      data.overrides = decodeSceneMap(raw).overrides;
    });
  });

  return data;
}

/**
 * Subscribe to the `virtualScene` topic — the active mod-defined
 * route override. Empty string means "no override; fall back to the
 * KSP scene".
 *
 * Must be called during component initialization (needs Svelte context).
 */
export function useVirtualScene(): VirtualSceneData {
  const telemetry = getKsp();
  let data = $state<VirtualSceneData>({ virtualScene: '' });

  $effect(() => {
    return telemetry.subscribe(VirtualSceneTopic, (raw) => {
      data.virtualScene = decodeVirtualScene(raw).virtualScene;
    });
  });

  return data;
}
