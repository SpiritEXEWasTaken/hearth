<script lang="ts">
	import { onMount } from 'svelte';
	import { get, put, post, errorText } from '#lib/api.ts';

	type EventInfo = { id: string; label: string; description: string; enabled: boolean; default_on: boolean };

	let events = $state<EventInfo[]>([]);
	let error = $state('');
	let info = $state('');
	let busy = $state(false);

	async function load() {
		try {
			events = await get<EventInfo[]>('/v1/notify/events');
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	async function toggle(e: EventInfo, on: boolean) {
		error = '';
		info = '';
		try {
			events = await put<EventInfo[]>(`/v1/notify/events/${e.id}`, { enabled: on });
		} catch (err) {
			error = errorText(err);
			await load();
		}
	}

	async function sample(ids: string[]) {
		error = '';
		info = '';
		busy = true;
		try {
			const r = await post<{ queued: number; sent_within_secs: number }>('/v1/notify/events/sample', { ids });
			info = `Sample sent to the queue; it arrives within ${r.sent_within_secs} seconds.`;
		} catch (err) {
			error = errorText(err);
		} finally {
			busy = false;
		}
	}
</script>

<div class="stack">
	<h3>What to tell me</h3>
	<p class="muted small">
		Each problem is told once, with one message when it is fine again. Several things at once arrive as one message.
	</p>
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	{#if info}<div class="notice ok" role="status">{info}</div>{/if}
	<ul class="events">
		{#each events as e (e.id)}
			<li data-event={e.id}>
				<label class="check">
					<input type="checkbox" checked={e.enabled} onchange={(ev) => toggle(e, ev.currentTarget.checked)} />
					<span>
						{e.label}
						<span class="hint">{e.description}</span>
					</span>
				</label>
				<button class="small" onclick={() => sample([e.id])} disabled={busy} title="Send a sample of this message">Sample</button>
			</li>
		{/each}
	</ul>
</div>

<style>
	h3 {
		margin-top: 0.4rem;
	}
	.events {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 0.6rem;
	}
	.events li {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: 0.8rem;
	}
	.check {
		display: flex;
		gap: 0.6rem;
		align-items: flex-start;
		font-weight: 400;
	}
	.hint {
		display: block;
	}
</style>
