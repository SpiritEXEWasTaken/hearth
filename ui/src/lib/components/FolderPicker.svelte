<script lang="ts">
	// Browse the server's folders (names only) and pick one. Admins only.
	import { get, errorText } from '#lib/api.ts';
	import Modal from './Modal.svelte';

	let { value, onpick }: { value: string; onpick: (path: string) => void } = $props();

	type Listing = { path: string; parent: string | null; folders: string[]; truncated: boolean };
	let open = $state(false);
	let listing = $state<Listing | null>(null);
	let error = $state('');

	async function show(path: string): Promise<boolean> {
		try {
			listing = await get<Listing>(`/v1/folders?path=${encodeURIComponent(path)}`);
			error = '';
			return true;
		} catch (e) {
			error = errorText(e);
			return false;
		}
	}

	async function start() {
		open = true;
		listing = null;
		// Start where the current value is; fall back to the top if it doesn't exist.
		if (!(value.startsWith('/') && (await show(value)))) await show('/');
	}

	const join = (dir: string, name: string) => (dir === '/' ? `/${name}` : `${dir}/${name}`);
</script>

<button type="button" class="small" onclick={start}>Browse…</button>

<Modal title="Pick a folder" bind:open>
	{#if error}<div class="notice bad">{error}</div>{/if}
	{#if listing}
		<p class="mono" data-testid="folder-path">{listing.path}</p>
		<ul>
			{#if listing.parent}
				<li><button type="button" class="ghost" onclick={() => show(listing!.parent!)}>.. (up)</button></li>
			{/if}
			{#each listing.folders as f (f)}
				<li><button type="button" class="ghost" onclick={() => show(join(listing!.path, f))}>{f}</button></li>
			{:else}
				<li class="muted small">No folders in here.</li>
			{/each}
		</ul>
		{#if listing.truncated}<p class="muted small">Only the first 1000 folders are shown.</p>{/if}
	{:else if !error}
		<p class="muted">Loading…</p>
	{/if}
	{#snippet actions()}
		<button type="button" onclick={() => (open = false)}>Cancel</button>
		<button
			type="button"
			class="primary"
			disabled={!listing}
			onclick={() => {
				onpick(listing!.path);
				open = false;
			}}>Use this folder</button
		>
	{/snippet}
</Modal>

<style>
	ul {
		list-style: none;
		margin: 0;
		padding: 0;
	}
	li button {
		width: 100%;
		justify-content: flex-start;
		text-align: left;
	}
	p {
		margin: 0;
		overflow-wrap: anywhere;
	}
</style>
