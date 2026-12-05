<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { resolveLink, type LinkTarget } from '#lib/link.ts';

	let target = $state<LinkTarget | null>(null);

	onMount(() => {
		target = resolveLink(page.url.searchParams);
		// Opening a page is harmless: installs still wait for the confirm button there.
		if (target.kind === 'goto') goto(target.path, { replaceState: true });
	});
</script>

<svelte:head><title>Add to Hearth</title></svelte:head>

<div class="stack" data-testid="link-page">
	<h1>Add to Hearth</h1>
	{#if target?.kind === 'goto'}
		<p class="muted">{target.summary}…</p>
	{:else if target?.kind === 'store_add'}
		<div class="notice warn" role="alert">
			<strong>Not from the official store.</strong> This link wants to add another store:
			<span class="mono">{target.url}</span>. This Hearth only uses its official store and does not add third-party
			stores yet, so nothing was changed.
		</div>
	{:else if target?.kind === 'invalid'}
		<div class="notice bad" role="alert">{target.reason} Nothing was changed.</div>
	{/if}
	<p><a href="/">Back to the dashboard</a></p>
</div>
