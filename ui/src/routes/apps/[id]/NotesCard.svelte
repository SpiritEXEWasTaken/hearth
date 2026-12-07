<script lang="ts">
	import { get, put, errorText } from '#lib/api.ts';

	let { appId, canChange }: { appId: string; canChange: boolean } = $props();
	let text = $state('');
	let saved = $state('');
	let editing = $state(false);
	let error = $state('');
	let busy = $state(false);

	async function load() {
		try {
			const n = await get<{ text: string }>(`/v1/apps/${encodeURIComponent(appId)}/notes`);
			saved = n.text;
			// Never replace what's being typed.
			if (!editing) text = n.text;
		} catch (e) {
			error = errorText(e);
		}
	}
	async function save() {
		busy = true;
		error = '';
		try {
			await put(`/v1/apps/${encodeURIComponent(appId)}/notes`, { text });
			saved = text;
			editing = false;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
	// The app page reloads the app every 5 s, which re-runs anything that reads appId even when it is the
	// same app. Only load the notes when it really is a different app.
	let loadedFor = '';
	$effect(() => {
		if (appId !== loadedFor) {
			loadedFor = appId;
			editing = false;
			load();
		}
	});
</script>

{#if saved || canChange}
	<div class="card stack" data-testid="notes-card">
		<div class="row">
			<h2>Notes</h2>
			<div class="spacer"></div>
			{#if canChange && !editing}
				<button class="small" onclick={() => (editing = true)}>{saved ? 'Edit' : 'Add notes'}</button>
			{/if}
		</div>
		{#if error}<div class="notice bad">{error}</div>{/if}
		{#if editing}
			<textarea rows="8" bind:value={text} placeholder="Known fixes, gotchas, what to do when it breaks…" aria-label="Notes"></textarea>
			<div class="row">
				<button class="primary" onclick={save} disabled={busy}>{busy ? 'Saving…' : 'Save'}</button>
				<button
					onclick={() => {
						text = saved;
						editing = false;
					}}>Cancel</button
				>
			</div>
		{:else if saved}
			<div class="notes">{saved}</div>
		{:else}
			<p class="muted small">Write down known fixes and gotchas for this app, so they're here when it breaks.</p>
		{/if}
	</div>
{/if}

<style>
	.notes {
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	textarea {
		font-family: var(--sans);
		font-size: 0.92rem;
	}
</style>
