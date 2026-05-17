<script lang="ts">
  // Dragonglass HUD shell — pure infrastructure.
  //
  // What this component does:
  //   1. Mounts <DragonglassRoot>, which registers the punch-through
  //      provider (the encoded-row canvas + rect registry that powers
  //      <PunchThrough> placeholders) and the CEF contextmenu blocker.
  //   2. Subscribes to GameTopic, SceneMapTopic, VirtualSceneTopic.
  //   3. Computes the effective scene: virtualScene wins if non-empty,
  //      otherwise the current KSP scene.
  //   4. Looks up `overrides[effective]` for a module specifier and
  //      dynamic-imports the module. The default export must be a
  //      Svelte component; it receives { kspScene, virtualScene } as
  //      props.
  //   5. If no override is registered for the current scene, renders
  //      nothing. DG installed alone is invisible.
  //
  // Mods register their views by publishing into SceneMapTopic from
  // C# (`SceneMapTopic.Instance.SetOverride(...)`) or via the
  // setOverride op from JS, and navigate by setting VirtualSceneTopic.

  import type { Component } from 'svelte';
  import { DragonglassRoot } from '@dragonglass/instruments';
  import { useGame, useSceneMap, useVirtualScene } from '@dragonglass/telemetry/svelte';

  const game = useGame();
  const sceneMap = useSceneMap();
  const virt = useVirtualScene();

  const effective = $derived(virt.virtualScene || game.scene || '');
  const spec = $derived<string | null>(
    effective ? (sceneMap.overrides[effective] ?? null) : null,
  );

  // Cache: one promise per specifier, resolved once and reused on
  // re-entry into the same scene.
  const cache = new Map<string, Promise<Component | null>>();

  let SceneComponent = $state<Component | null>(null);

  $effect(() => {
    const s = spec;
    if (!s) {
      SceneComponent = null;
      return;
    }
    let p = cache.get(s);
    if (!p) {
      p = import(/* @vite-ignore */ s)
        .then((m) => (m?.default ?? null) as Component | null)
        .catch((err) => {
          console.error('[dragonglass] scene module failed to load', s, err);
          return null;
        });
      cache.set(s, p);
    }
    let cancelled = false;
    p.then((C) => {
      if (!cancelled) SceneComponent = C;
    });
    return () => {
      cancelled = true;
    };
  });
</script>

<DragonglassRoot>
  {#if SceneComponent}
    <SceneComponent kspScene={game.scene} virtualScene={virt.virtualScene} />
  {/if}
</DragonglassRoot>
