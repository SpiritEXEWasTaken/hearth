<script lang="ts">
	// Add-ons of this app (from its store entry): add one, link one that's already running.
	import { onMount } from 'svelte';
	import { get, post, errorText } from '#lib/api.ts';
	import type { AppDetail, AddonView, AppAddons } from '#lib/types.ts';
	import { session } from '#lib/session.svelte.ts';
	let { app }: { app: AppDetail } = $props();

	let info = $state<AppAddons | null>(null);
	let error = $state('');
	let busy = $state(false);

	async function load() {
		try {
			info = await get<AppAddons>(`/v1/apps/${encodeURIComponent(app.id)}/addons`);
		} catch {
			info = null;
		}
	}
	onMount(load);

	async function link(a: AddonView) {
		busy = true;
		try {
			await post(`/v1/apps/${encodeURIComponent(app.id)}/addons`, { app: a.existing });
			error = '';
			await load();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
</script>

{#if info && (info.parent || info.addons.length)}
	<div class="card stack" data-testid="addons-card">
		<h2>Add-ons</h2>
		{#if error}<div class="notice bad">{error}</div>{/if}
		{#if info.parent}
			<p class="small">An add-on of <a href={`/apps/${encodeURIComponent(info.parent)}`}>{info.parent}</a>.</p>
		{/if}
		{#each info.addons as a (a.entry)}
			<div class="addon">
				<span><strong>{a.name}</strong><span class="muted small">{a.reason}</span></span>
				{#if a.app}
					<a class="small" href={`/apps/${encodeURIComponent(a.app)}`}>Installed: {a.app}</a>
				{:else if a.existing && session.isAdmin}
					<button class="small" onclick={() => link(a)} disabled={busy}>Link running “{a.existing}”</button>
				{:else if a.provided_by}
					<span class="small muted">Already provided by {a.provided_by} (built in)</span>
				{:else if session.isAdmin}
					<a class="small" href={`/store/${encodeURIComponent(a.entry)}?parent=${encodeURIComponent(app.id)}`}>Add…</a>
				{/if}
			</div>
		{/each}
	</div>
{/if}

<style>
	.addon {
		display: flex;
		justify-content: space-between;
		gap: 0.8rem;
		align-items: center;
	}
	.addon span {
		display: flex;
		flex-direction: column;
	}
	p {
		margin: 0;
	}
</style>
