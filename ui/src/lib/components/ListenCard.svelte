<script lang="ts">
	// Where the web UI listens: every address, or only the ticked ones. A change made here goes back on
	// its own unless it's kept, so a wrong choice can't lock you out.
	import { onMount } from 'svelte';
	import { get, put, post, errorText } from '#lib/api.ts';
	import type { ListenView } from '#lib/types.ts';

	let v = $state<ListenView | null>(null);
	let error = $state('');
	let busy = $state(false);
	let mode = $state<'all' | 'only'>('all');
	let ticked = $state<string[]>([]);
	let now = $state(Date.now() / 1000);

	function fill(x: ListenView) {
		v = x;
		mode = x.chosen ? 'only' : 'all';
		ticked = x.chosen ? [...x.chosen] : x.choices.filter((c) => c.label !== 'this server only').map((c) => c.ip);
	}

	async function load() {
		try {
			fill(await get<ListenView>('/v1/web/listen'));
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}

	onMount(() => {
		load();
		const t = setInterval(() => {
			now = Date.now() / 1000;
			if (v?.pending_until && now > v.pending_until + 2) load();
		}, 1000);
		return () => clearInterval(t);
	});

	const current = $derived(v?.choices.find((c) => c.current)?.ip ?? null);
	const dirty = $derived.by(() => {
		if (!v) return false;
		if (mode === 'all') return v.chosen !== null;
		const a = [...ticked].sort().join(',');
		return v.chosen === null || a !== [...v.chosen].sort().join(',');
	});
	// Saving would stop the address this page is using.
	const cutsOff = $derived(mode === 'only' && current !== null && !ticked.includes(current));
	const left = $derived(v?.pending_until ? Math.max(0, Math.round(v.pending_until - now)) : 0);

	async function save() {
		busy = true;
		try {
			fill(await put<ListenView>('/v1/web/listen', { addresses: mode === 'all' ? null : ticked }));
			error = '';
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}

	async function keep() {
		busy = true;
		try {
			fill(await post<ListenView>('/v1/web/listen/keep'));
			error = '';
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
</script>

<div class="stack" data-testid="listen-card">
	<h3>Where the web UI listens</h3>
	{#if error}<div class="notice bad">{error}</div>{/if}
	{#if v}
		{#if v.pending_until}
			<div class="notice warn" role="status">
				<div>New addresses are on trial. They go back in <strong>{left} s</strong> unless you keep them.</div>
				<div><button class="primary small" onclick={keep} disabled={busy}>Keep these addresses</button></div>
			</div>
		{/if}
		<p class="small muted">
			Normally Hearth answers on every address of this server (port {v.port}). Pick only some to free port {v.port} on
			the others for another app. Apps on their own name (<span class="mono">https://app.yourname.duckdns.org</span>)
			are served through these addresses too.
		</p>
		{#if v.redirect_port}
			<p class="small muted" data-testid="redirect-note">
				{#if v.redirect_listening.length}
					Plain <span class="mono">http://</span> on port {v.redirect_port} sends browsers on to HTTPS, on the same addresses.
				{:else}
					Port {v.redirect_port} should send <span class="mono">http://</span> visitors on to HTTPS, but another program is using it.
				{/if}
			</p>
		{/if}
		<label class="check">
			<input type="radio" name="listen-mode" value="all" bind:group={mode} />
			<span>Every address</span>
		</label>
		<label class="check">
			<input type="radio" name="listen-mode" value="only" bind:group={mode} />
			<span>Only these:</span>
		</label>
		{#if mode === 'only'}
			<div class="choices">
				{#each v.choices as c (c.ip)}
					<label class="check">
						<input type="checkbox" value={c.ip} bind:group={ticked} />
						<span><span class="mono">{c.ip}</span> <span class="muted small">{c.label}{c.current ? ' · you are using this one' : ''}</span></span>
					</label>
				{/each}
			</div>
		{/if}
		{#each v.not_listening as a (a)}
			<div class="notice warn small">Not listening on {a} yet (the address isn't on this server right now; Hearth tries again every 30 seconds).</div>
		{/each}
		{#if cutsOff}
			<div class="notice warn">
				You're using <span class="mono">{current}</span>, which isn't ticked: this page stops working after saving. Open Hearth on
				a ticked address within 2 minutes and press <em>Keep</em> there, or it goes back on its own.
			</div>
		{/if}
		{#if dirty}
			<div>
				<button class="primary" onclick={save} disabled={busy || (mode === 'only' && ticked.length === 0)}>Save addresses</button>
			</div>
		{/if}
		<p class="small muted">Locked out anyway? On the server, <span class="mono">sudo hearth web listen --all</span> brings back every address.</p>
	{/if}
</div>

<style>
	h3 {
		margin: 0;
		font-size: 1rem;
	}
	p {
		margin: 0;
	}
	.choices {
		padding-left: 1.6rem;
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
	}
	label.check {
		display: flex;
		gap: 0.6rem;
		align-items: flex-start;
	}
	label.check input {
		margin-top: 0.25rem;
	}
	.notice {
		display: flex;
		flex-direction: column;
		gap: 0.5rem;
	}
</style>
