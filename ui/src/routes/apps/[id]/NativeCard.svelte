<script lang="ts">
	// A program Hearth installed: into a person's home folder (`kind: native`) or as a system
	// package with apt (`kind: package`). Its version, and the Update button that runs the store
	// entry's own update steps. No Docker here.
	import { onMount } from 'svelte';
	import { get, post, errorText } from '#lib/api.ts';
	import type { AppDetail, AppStoreInfo, StoreEntry } from '#lib/types.ts';
	import type { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Icon from '#lib/components/Icon.svelte';

	let {
		app,
		canChange,
		job,
		onchange
	}: { app: AppDetail; canChange: boolean; job: JobRun; onchange: () => void } = $props();

	let version = $state<string | null>(null);
	let versionAnswer = $state(true);
	let program = $state(false);
	let entryName = $state<string | null>(null);
	let error = $state('');

	async function load() {
		error = '';
		const v = await get<{ ok: boolean; version: string | null }>(
			`/v1/apps/${encodeURIComponent(app.id)}/native-version`
		).catch(() => null);
		version = v?.version ?? null;
		versionAnswer = !!v;
		const info = await get<AppStoreInfo>(`/v1/apps/${encodeURIComponent(app.id)}/store`).catch(() => null);
		if (!info?.entry) return;
		entryName = info.name;
		const e = await get<{ entry: StoreEntry }>(`/v1/store/apps/${encodeURIComponent(info.entry)}`).catch(
			() => null
		);
		program = e?.entry?.kind === 'native' || e?.entry?.kind === 'package';
	}
	onMount(load);

	async function update() {
		error = '';
		await job.run(`Updating ${app.title}`, () =>
			post(`/v1/apps/${encodeURIComponent(app.id)}/native-update`, {})
		);
		await load();
		onchange();
	}
</script>

<div class="card stack" data-testid="native-card">
	<h2>{app.kind === 'package' ? 'System package' : 'Program'}</h2>
	{#if error}<div class="notice bad">{error}</div>{/if}
	<dl>
		<dt>Installed version</dt>
		<dd>{version ?? (versionAnswer ? 'the program printed no version' : 'unknown')}</dd>
		{#if entryName}
			<dt>Store entry</dt>
			<dd>{entryName}</dd>
		{/if}
		{#if app.kind === 'package'}
			<dt>Installed</dt>
			<dd>for every user on this server, with apt</dd>
		{:else}
			<dt>Runs</dt>
			<dd>only when its user starts it{#if app.unit}; its service is {app.unit.active_state}{/if}</dd>
		{/if}
	</dl>
	{#if program && canChange}
		<div class="row">
			<button onclick={update} disabled={job.active}>
				<Icon name="update" size={18} /> Update to the newest version
			</button>
		</div>
		<p class="muted small">
			{#if app.kind === 'package'}
				Hearth runs the store entry's own update steps: apt installs the newer version. If they fail, nothing
				else changes.
			{:else}
				Hearth runs the store entry's own update steps for this user. If they fail, nothing else changes.
			{/if}
		</p>
	{:else if canChange}
		<p class="muted small">
			This program isn't linked to a store entry, so Hearth can't update it. Update it the way it was installed.
		</p>
	{/if}
</div>

<style>
	dl {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: 0.4rem 1rem;
		margin: 0;
		font-size: 0.9rem;
	}
	dt {
		color: var(--text-muted);
	}
	dd {
		margin: 0;
		word-break: break-word;
	}
	p {
		margin: 0;
	}
</style>
