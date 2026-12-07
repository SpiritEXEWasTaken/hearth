<script lang="ts">
	import { onMount } from 'svelte';
	import { get, post, del, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import type { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Modal from '#lib/components/Modal.svelte';
	import Icon from '#lib/components/Icon.svelte';

	type Action = 'start' | 'stop' | 'restart' | 'wait';
	type Step = { action: Action; app?: string; secs?: number };
	type Recipe = { id: string; name: string; steps: Step[] };

	let { job }: { job: JobRun } = $props();
	let recipes = $state<Recipe[]>([]);
	let apps = $state<{ id: string; title: string }[]>([]);
	let error = $state('');
	let editOpen = $state(false);
	let editing = $state<Recipe>({ id: '', name: '', steps: [] });
	let isNew = $state(true);
	let runOpen = $state(false);
	let runRecipe = $state<Recipe | null>(null);
	let runSteps = $state<string[]>([]);

	const WORD: Record<Action, string> = { start: 'Start', stop: 'Stop', restart: 'Restart', wait: 'Wait' };
	const title = (id?: string) => apps.find((a) => a.id === id)?.title ?? id ?? '?';
	const slug = (s: string) =>
		s.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 40) || 'recipe';

	async function load() {
		error = '';
		try {
			[recipes, apps] = await Promise.all([get<Recipe[]>('/v1/recipes'), get<{ id: string; title: string }[]>('/v1/apps')]);
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	function newRecipe(example = false) {
		isNew = true;
		const has = (id: string) => apps.some((a) => a.id === id);
		editing =
			example && has('homeassistant') && has('music-assistant')
				? {
						id: '',
						name: 'Home Assistant, then Music Assistant',
						steps: [
							{ action: 'restart', app: 'homeassistant' },
							{ action: 'wait', secs: 15 },
							{ action: 'restart', app: 'music-assistant' }
						]
					}
				: { id: '', name: '', steps: [{ action: 'restart', app: apps[0]?.id }] };
		editOpen = true;
	}
	function edit(r: Recipe) {
		isNew = false;
		editing = JSON.parse(JSON.stringify(r));
		editOpen = true;
	}
	async function save() {
		error = '';
		try {
			const r = { ...editing, id: isNew ? slug(editing.name) : editing.id };
			r.steps = r.steps.map((s) => (s.action === 'wait' ? { action: s.action, secs: Number(s.secs) || 0 } : { action: s.action, app: s.app }));
			await post('/v1/recipes', r);
			editOpen = false;
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}
	async function remove(r: Recipe) {
		if (!confirm(`Delete the recipe "${r.name}"?`)) return;
		try {
			await del(`/v1/recipes/${encodeURIComponent(r.id)}`);
			await load();
		} catch (e) {
			error = errorText(e);
		}
	}
	async function review(r: Recipe) {
		error = '';
		try {
			runSteps = (await post<{ steps: string[] }>(`/v1/recipes/${encodeURIComponent(r.id)}/run`, { dry_run: true })).steps;
			runRecipe = r;
			runOpen = true;
		} catch (e) {
			error = errorText(e);
		}
	}
	async function run() {
		const r = runRecipe;
		runOpen = false;
		if (r) await job.run(`Running "${r.name}"`, () => post(`/v1/recipes/${encodeURIComponent(r.id)}/run`, {}));
	}
</script>

<div class="stack">
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	<section class="card stack" data-testid="recipes">
		<div class="row">
			<h2>Restart recipes</h2>
			<div class="spacer"></div>
			{#if session.isAdmin}
				<button class="small" onclick={() => newRecipe(false)}><Icon name="plus" size={16} /> New recipe</button>
			{/if}
		</div>
		<p class="muted small">
			Several restarts in a row as one button. Each start or restart waits until the app is healthy before the next
			step; if a step fails, the rest don't run.
		</p>
		{#if recipes.length === 0}
			<p class="muted">No recipes yet.</p>
			{#if session.isAdmin && apps.some((a) => a.id === 'homeassistant') && apps.some((a) => a.id === 'music-assistant')}
				<div><button class="small" onclick={() => newRecipe(true)}>Start from "Home Assistant, then Music Assistant"</button></div>
			{/if}
		{/if}
		{#each recipes as r (r.id)}
			<div class="recipe">
				<div class="info">
					<b>{r.name}</b>
					<div class="muted small">
						{#each r.steps as s, i}{i ? ' → ' : ''}{s.action === 'wait' ? `wait ${s.secs} s` : `${WORD[s.action].toLowerCase()} ${title(s.app)}`}{/each}
					</div>
				</div>
				{#if session.isAdmin}
					<div class="row">
						<button class="small primary" onclick={() => review(r)} disabled={job.active}><Icon name="play" size={14} /> Run</button>
						<button class="small" onclick={() => edit(r)}>Edit</button>
						<button class="small danger" onclick={() => remove(r)} aria-label="Delete {r.name}"><Icon name="trash" size={15} /></button>
					</div>
				{/if}
			</div>
		{/each}
	</section>
</div>

<Modal title={isNew ? 'New recipe' : 'Edit recipe'} bind:open={editOpen} wide>
	<div class="stack">
		<label>Name <input bind:value={editing.name} placeholder="e.g. Fix the Echo Dot after HA restarts" /></label>
		{#each editing.steps as s, i (i)}
			<div class="step">
				<span class="n">{i + 1}</span>
				<select bind:value={s.action} aria-label="Step {i + 1} action">
					{#each Object.entries(WORD) as [k, w]}<option value={k}>{w}</option>{/each}
				</select>
				{#if s.action === 'wait'}
					<input type="number" min="1" max="600" bind:value={s.secs} aria-label="Seconds" placeholder="seconds" />
				{:else}
					<select bind:value={s.app} aria-label="Step {i + 1} app">
						{#each apps as a (a.id)}<option value={a.id}>{a.title}</option>{/each}
					</select>
				{/if}
				<button class="small ghost" onclick={() => editing.steps.splice(i, 1)} aria-label="Remove step {i + 1}" disabled={editing.steps.length === 1}
					><Icon name="close" size={15} /></button
				>
			</div>
		{/each}
		<div>
			<button class="small" onclick={() => editing.steps.push({ action: 'restart', app: apps[0]?.id })} disabled={editing.steps.length >= 20}
				><Icon name="plus" size={15} /> Add step</button
			>
		</div>
	</div>
	{#snippet actions()}
		<button onclick={() => (editOpen = false)}>Cancel</button>
		<button class="primary" onclick={save} disabled={!editing.name.trim()}>Save</button>
	{/snippet}
</Modal>

<Modal title="Run {runRecipe?.name ?? ''}?" bind:open={runOpen}>
	<ol class="steps">
		{#each runSteps as s}<li>{s}</li>{/each}
	</ol>
	<p class="muted small">Apps restart while this runs.</p>
	{#snippet actions()}
		<button onclick={() => (runOpen = false)}>Cancel</button>
		<button class="primary" onclick={run}>Run now</button>
	{/snippet}
</Modal>

<style>
	.recipe {
		display: flex;
		align-items: center;
		gap: 0.75rem;
		flex-wrap: wrap;
		padding-top: 0.75rem;
		border-top: 1px solid var(--border);
	}
	.info {
		flex: 1;
		min-width: 12rem;
	}
	.step {
		display: flex;
		align-items: center;
		gap: 0.5rem;
	}
	.step select,
	.step input {
		flex: 1;
		min-width: 0;
	}
	.n {
		width: 1.4rem;
		text-align: right;
		color: var(--text-muted);
		font-weight: 650;
	}
	.steps {
		margin: 0;
		padding-left: 1.3rem;
	}
</style>
