import '../../src/app.css';
import { mount } from 'svelte';
import { editParticipant } from '../../src/lib/stores/editParticipant';
import Harness from './Harness.svelte';

const params = new URLSearchParams(location.search);
document.documentElement.dataset.theme = params.get('theme') || 'light';
// App.svelte normally owns startup. Use its real participant, not a ready flag.
// The negative control deliberately omits startup to prove readonly still holds.
if (params.get('edit') !== 'unready') await editParticipant.start();
mount(Harness, { target: document.getElementById('app')! });
