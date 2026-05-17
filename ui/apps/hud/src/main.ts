import { mount } from 'svelte';
import Hud from './Hud.svelte';
import '@dragonglass/instruments/theme/tokens.css';

mount(Hud, { target: document.getElementById('app')! });
