<script lang="ts">
	import { onMount } from 'svelte';
	import { get, put, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import Icon from '#lib/components/Icon.svelte';

	// Global defaults, stored as the `global_defaults` setting (JSON). Filled into every install
	// and Easy Config form. Empty means "ask each time".
	type Defaults = {
		tz: string | null;
		puid: number | null;
		pgid: number | null;
		lang: string | null;
		folders: Record<string, string>;
	};
	type Row = { name: string; path: string };

	let tz = $state('');
	let puid = $state('');
	let pgid = $state('');
	let lang = $state('');
	let rows = $state<Row[]>([]);
	let zones = $state<string[]>([]);
	let serverZone = $state<string | null>(null);
	let zoneFilter = $state('');
	const browserZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
	let msg = $state<{ tone: 'ok' | 'bad'; text: string } | null>(null);
	let busy = $state(false);
	let loaded = $state(false);

	const filteredZones = $derived(
		zones.filter((z) => z.toLowerCase().includes(zoneFilter.trim().toLowerCase()))
	);

	async function load() {
		try {
			const s = await get<Record<string, { value: string }>>('/v1/settings');
			const d: Defaults = JSON.parse(s.global_defaults?.value || '{}');
			tz = d.tz ?? '';
			puid = d.puid == null ? '' : String(d.puid);
			pgid = d.pgid == null ? '' : String(d.pgid);
			lang = d.lang ?? '';
			rows = Object.entries(d.folders ?? {}).map(([name, path]) => ({ name, path }));
			const z = await get<{ server: string | null; zones: string[] }>('/v1/timezones');
			zones = z.zones;
			serverZone = z.server;
			msg = null;
		} catch (e) {
			msg = { tone: 'bad', text: errorText(e) };
		} finally {
			loaded = true;
		}
	}
	onMount(load);

	// The form's values as the daemon's Defaults shape. Blank means unset.
	function build(): Defaults {
		const num = (s: string) => (s.trim() === '' ? null : Number(s));
		const folders: Record<string, string> = {};
		for (const r of rows) {
			if (r.name.trim() && r.path.trim()) folders[r.name.trim()] = r.path.trim();
		}
		return {
			tz: tz.trim() || null,
			puid: num(puid),
			pgid: num(pgid),
			lang: lang.trim() || null,
			folders
		};
	}

	function localProblems(d: Defaults): string[] {
		const out: string[] = [];
		if (d.puid != null && !(Number.isInteger(d.puid) && d.puid >= 0)) out.push('User id must be a whole number');
		if (d.pgid != null && !(Number.isInteger(d.pgid) && d.pgid >= 0)) out.push('Group id must be a whole number');
		if (rows.some((r) => (r.name.trim() === '') !== (r.path.trim() === ''))) {
			out.push('Each folder needs a name and a path');
		}
		return out;
	}

	async function save() {
		const d = build();
		const problems = localProblems(d);
		if (problems.length) {
			msg = { tone: 'bad', text: problems.join('; ') };
			return;
		}
		busy = true;
		try {
			await put('/v1/settings', { key: 'global_defaults', value: JSON.stringify(d) });
			await load();
			// Set after the reload, which clears the message.
			msg = { tone: 'ok', text: 'Saved. New installs and Easy Config forms use these values.' };
		} catch (e) {
			msg = { tone: 'bad', text: errorText(e) };
		} finally {
			busy = false;
		}
	}
</script>

<section class="card stack" id="defaults">
	<h2><Icon name="info" size={18} /> Defaults</h2>
	<p class="small muted">
		Set once. Every install and settings form fills these in, so you don't have to type them again. Leave a field empty
		to be asked each time.
	</p>
	{#if !loaded}
		<div class="muted">Loading…</div>
	{:else}
		<label>
			Time zone
			<input bind:value={tz} autocomplete="off" disabled={!session.isAdmin} />
		</label>
		{#if session.isAdmin}
			<input class="filter" placeholder="Search time zones" bind:value={zoneFilter} aria-label="Search time zones" />
			<select size="6" aria-label="Time zones" onchange={(e) => (tz = e.currentTarget.value)}>
				{#if serverZone}<option class="detected" value={serverZone}>This server: {serverZone}</option>{/if}
				{#if browserZone && browserZone !== serverZone}
					<option class="detected" value={browserZone}>This browser: {browserZone}</option>
				{/if}
				{#each filteredZones as z (z)}<option value={z} selected={z === tz}>{z}</option>{/each}
			</select>
		{/if}

		<div class="grid2">
			<label>
				User id (PUID)
				<input inputmode="numeric" bind:value={puid} disabled={!session.isAdmin} />
			</label>
			<label>
				Group id (PGID)
				<input inputmode="numeric" bind:value={pgid} disabled={!session.isAdmin} />
			</label>
		</div>

		<label>
			Language (LANG)
			<input bind:value={lang} placeholder="en_US" autocomplete="off" disabled={!session.isAdmin} />
		</label>

		<div class="small muted">Media and download folders (on this server)</div>
		{#each rows as r, i (i)}
			<div class="row">
				<input placeholder="name, e.g. movies" bind:value={r.name} disabled={!session.isAdmin} aria-label="Folder name" />
				<input class="mono" placeholder="/srv/media/movies" bind:value={r.path} disabled={!session.isAdmin} aria-label="Folder path" />
				{#if session.isAdmin}
					<button onclick={() => (rows = rows.filter((_, j) => j !== i))}>Remove</button>
				{/if}
			</div>
		{/each}
		{#if session.isAdmin}
			<div class="row">
				<button onclick={() => (rows = [...rows, { name: '', path: '' }])}>Add a folder</button>
			</div>
		{/if}

		{#if msg}<div class="notice {msg.tone === 'bad' ? 'bad' : 'ok'}">{msg.text}</div>{/if}
		{#if session.isAdmin}
			<div class="row">
				<div class="spacer"></div>
				<button class="primary" onclick={save} disabled={busy}>{busy ? 'Saving…' : 'Save defaults'}</button>
			</div>
		{:else}
			<div class="small muted">Only admins can change defaults.</div>
		{/if}
	{/if}
</section>

<style>
	.filter {
		margin-top: 0.3rem;
	}
	select {
		width: 100%;
	}
	.detected {
		color: var(--info);
		font-weight: 600;
	}
	.grid2 {
		display: grid;
		grid-template-columns: 1fr 1fr;
		gap: 0.75rem;
	}
</style>
