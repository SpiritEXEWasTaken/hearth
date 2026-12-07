<script lang="ts">
	import { onMount } from 'svelte';
	import { get, errorText } from '#lib/api.ts';

	type Owner = { app: string; role: string };
	type Row = { proto: string; port: number; owners: Owner[]; open: boolean; clash: boolean };
	type PortMap = { ports: Row[]; clashes: number; warnings: string[] };

	let map = $state<PortMap | null>(null);
	let error = $state('');
	let showOther = $state(false);

	const ROLE: Record<string, string> = { published: 'app port', web: 'web page', https: 'HTTPS', 'web ui': 'Hearth web UI', redirect: 'Hearth HTTP→HTTPS' };
	const rows = $derived((map?.ports ?? []).filter((r) => showOther || r.owners.length > 0));
	const other = $derived((map?.ports ?? []).filter((r) => r.owners.length === 0).length);

	async function load() {
		error = '';
		try {
			map = await get<PortMap>('/v1/ports');
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);
</script>

<div class="stack">
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	<section class="card stack" data-testid="ports">
		<div class="row">
			<h2>Ports</h2>
			<div class="spacer"></div>
			<button class="small" onclick={load}>Refresh</button>
		</div>
		{#if map}
			{#if map.clashes > 0}
				<div class="notice bad" role="alert">{map.clashes} port{map.clashes === 1 ? ' is' : 's are'} wanted by more than one app.</div>
			{:else}
				<div class="muted small">No two apps want the same port.</div>
			{/if}
			{#each map.warnings as w}<div class="notice warn">{w}</div>{/each}
			<label class="small"><input type="checkbox" bind:checked={showOther} /> Show {other} other open port{other === 1 ? '' : 's'} (not from a Hearth app)</label>
			<table>
				<thead><tr><th>Port</th><th>Type</th><th>Used by</th><th>Open now</th></tr></thead>
				<tbody>
					{#each rows as r (r.proto + r.port)}
						<tr data-port={r.port} class:clash={r.clash}>
							<td><b>{r.port}</b></td>
							<td>{r.proto.toUpperCase()}</td>
							<td>
								{#if r.owners.length === 0}<span class="muted">not from a Hearth app</span>{/if}
								{#each r.owners as o, i}{i ? ', ' : ''}{o.app === 'hearth' ? '' : o.app + ' '}<span class="muted">({ROLE[o.role] ?? o.role})</span>{/each}
								{#if r.clash}<span class="badge bad">Clash</span>{/if}
							</td>
							<td>{#if r.open}<span class="badge ok">Yes</span>{:else}<span class="muted">No</span>{/if}</td>
						</tr>
					{/each}
				</tbody>
			</table>
		{:else if !error}
			<div class="muted">Loading…</div>
		{/if}
	</section>
</div>

<style>
	table {
		width: 100%;
		border-collapse: collapse;
	}
	th,
	td {
		text-align: left;
		padding: 0.35rem 0.5rem;
		border-bottom: 1px solid var(--border);
	}
	tr.clash td {
		background: color-mix(in srgb, var(--bad, #c33) 10%, transparent);
	}
</style>
