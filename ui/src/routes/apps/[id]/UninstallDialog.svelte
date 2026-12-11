<script lang="ts">
	// Uninstalls one app (or removes one add-on), after saying what will happen for its kind.
	// Used by the Overview tab's Uninstall card and by the Add-ons card's Remove buttons.
	import { get, post, errorText } from '#lib/api.ts';
	import type { AppDetail, AppAddons, AppStoreInfo, StoreEntry } from '#lib/types.ts';
	import type { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Modal from '#lib/components/Modal.svelte';

	let {
		id,
		open = $bindable(false),
		job,
		ondone
	}: { id: string; open: boolean; job: JobRun; ondone: () => void } = $props();

	let app = $state<AppDetail | null>(null);
	let addons = $state<string[]>([]);
	let error = $state('');
	let deleteData = $state(false);
	let withAddons = $state(false);
	let typed = $state('');
	// A program installed from the store also removes the files its entry owns.
	let program = $state(false);

	async function load() {
		app = null;
		error = '';
		deleteData = false;
		withAddons = false;
		typed = '';
		program = false;
		try {
			app = await get<AppDetail>(`/v1/apps/${encodeURIComponent(id)}`);
			const a = await get<AppAddons>(`/v1/apps/${encodeURIComponent(id)}/addons`).catch(() => null);
			addons = a?.installed ?? [];
			if (app.kind === 'native' || app.kind === 'package') {
				const info = await get<AppStoreInfo>(`/v1/apps/${encodeURIComponent(id)}/store`).catch(() => null);
				if (info?.entry) {
					const e = await get<{ entry: StoreEntry }>(
						`/v1/store/apps/${encodeURIComponent(info.entry)}`
					).catch(() => null);
					program = e?.entry?.kind === 'native' || e?.entry?.kind === 'package';
				}
			}
		} catch (e) {
			error = errorText(e);
		}
	}
	$effect(() => {
		if (open) load();
	});

	const compose = $derived(app?.kind === 'compose');
	// Deleting data can't be undone: the app's name must be typed to confirm.
	const ready = $derived(!!app && (!deleteData || typed.trim() === id));

	async function one(appId: string, title: string): Promise<boolean> {
		const done = await job.run(`Uninstalling ${title}`, () =>
			post(`/v1/apps/${encodeURIComponent(appId)}/uninstall`, { delete_data: deleteData })
		);
		return done?.status === 'succeeded';
	}

	async function go() {
		if (!app) return;
		open = false;
		const list = withAddons ? [...addons] : [];
		for (const a of list) {
			if (!(await one(a, a))) return;
		}
		if (await one(id, app.title)) ondone();
	}
</script>

<Modal title={app ? `Uninstall ${app.title}?` : 'Uninstall'} bind:open>
	{#if error}
		<div class="notice bad">{error}</div>
	{:else if !app}
		<p class="muted">Loading…</p>
	{:else}
		<div class="stack">
			{#if compose}
				<p>Hearth stops and removes its containers. Its settings are moved to <span class="mono">/var/lib/hearth/removed/</span>, so nothing is lost by accident.</p>
				<label class="check">
					<input type="checkbox" bind:checked={deleteData} />
					<span>Also <strong>delete its data</strong>: its Docker volumes and its own folders in <span class="mono">/DATA/AppData/{id}</span> or Hearth's data folder. Other folders it uses (like your media) are never deleted.</span>
				</label>
				{#if deleteData}
					<label>
						Type <strong class="mono">{id}</strong> to confirm. This can't be undone.
						<input class="mono" bind:value={typed} autocomplete="off" aria-label="Type the app name to confirm" />
					</label>
				{:else}
					<p class="small muted">Its data is kept: installing it again later picks it up.</p>
				{/if}
			{:else if app.kind === 'native' && program}
				<p>
					Hearth removes the program's own files and folders (the ones the store entry owns, inside<span
						class="mono">.local/</span
					>) and stops its service if it has one. <strong>The user's settings and other files stay</strong>: sign in
					again after a new install and everything is as it was. Hearth's own record moves to<span class="mono"
						>/var/lib/hearth/removed/</span
					>.
				</p>
			{:else if app.kind === 'native'}
				<p>Hearth stops the program and removes its service. Its folder in Hearth is moved to <span class="mono">/var/lib/hearth/removed/</span>; the program's own files stay.</p>
			{:else if app.kind === 'service'}
				<p>Hearth stops showing it. <strong>The service itself keeps running</strong> as it is.</p>
			{:else if app.kind === 'package' && program}
				<p>
					Hearth removes the package with apt, and the repository it added. <strong>Its settings stay</strong>,
					so installing it again picks them up. Hearth's own record moves to <span class="mono"
						>/var/lib/hearth/removed/</span
					>.
				</p>
			{:else if app.kind === 'package'}
				<p>Hearth stops showing it. The package stays installed.</p>
			{:else}
				<p>Hearth removes the link. Nothing else changes.</p>
			{/if}
			{#if addons.length}
				<label class="check">
					<input type="checkbox" bind:checked={withAddons} />
					<span>Also uninstall its add-ons: {addons.join(', ')}{deleteData ? ' (and their data)' : ''}</span>
				</label>
				{#if !withAddons}<p class="small muted">Its add-ons stay installed.</p>{/if}
			{/if}
		</div>
	{/if}
	{#snippet actions()}
		<button onclick={() => (open = false)}>Cancel</button>
		<button class="danger" onclick={go} disabled={!ready || job.active}>{deleteData ? 'Uninstall and delete data' : 'Uninstall'}</button>
	{/snippet}
</Modal>

<style>
	p {
		margin: 0;
	}
	.check {
		display: flex;
		gap: 0.6rem;
		align-items: flex-start;
	}
	.check input {
		margin-top: 0.25rem;
	}
</style>
