<script lang="ts">
	import { onMount } from 'svelte';
	import { get, post, errorText } from '#lib/api.ts';
	import type { AppDetail, ApplyPlan } from '#lib/types.ts';
	import type { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Modal from '#lib/components/Modal.svelte';
	import Diff from '#lib/components/Diff.svelte';
	import FolderPicker from '#lib/components/FolderPicker.svelte';

	// One setting of the app's compose file (from hearth_store::easy::Field).
	type Field = {
		service: string;
		location: string;
		label: string;
		value: string;
		kind: 'text' | 'secret' | 'switch' | 'port' | 'time_zone' | 'user' | 'group' | 'folder' | 'language';
		container?: number;
		container_path?: string;
		help?: string;
	};

	let {
		app,
		canChange,
		job,
		onchange
	}: { app: AppDetail; canChange: boolean; job: JobRun; onchange: () => void } = $props();

	// Global defaults (Settings → Defaults): time zone, ids and language.
	let defaults = $state<{
		tz: string | null;
		puid: number | null;
		pgid: number | null;
		lang: string | null;
		folders: Record<string, string>;
	}>({ tz: null, puid: null, pgid: null, lang: null, folders: {} });
	// Port check results, by field key (from GET /v1/ports/check).
	type PortStatus = { free: boolean; used_by: string[]; listening: boolean };
	let portStatus = $state<Record<string, PortStatus>>({});
	const defaultFor = (f: Field): string | null => {
		const d = defaults;
		switch (f.kind) {
			case 'time_zone':
				return d.tz;
			case 'user':
				return d.puid == null ? null : String(d.puid);
			case 'group':
				return d.pgid == null ? null : String(d.pgid);
			case 'language':
				return d.lang;
			default:
				return null;
		}
	};
	let fields = $state<Field[]>([]);
	let original = $state<Record<string, string>>({});
	let values = $state<Record<string, string>>({});
	let zones = $state<string[]>([]);
	let serverZone = $state<string | null>(null);
	// The browser's zone, shown as a second hint when it differs from the server's.
	const browserZone = Intl.DateTimeFormat().resolvedOptions().timeZone;
	let zoneFilter = $state('');
	let shown = $state<Record<string, boolean>>({});
	let error = $state('');
	let loading = $state(true);
	let busy = $state(false);
	let reviewing = $state(false);
	let plan = $state<ApplyPlan | null>(null);
	let message = $state('');

	const path = $derived(`/v1/apps/${encodeURIComponent(app.id)}/easy`);
	const key = (f: Field) => `${f.service}|${f.location}`;
	const changed = $derived(fields.filter((f) => values[key(f)] !== original[key(f)]));
	const problems = $derived(
		changed.flatMap((f) => {
			const v = values[key(f)];
			if (f.kind === 'port' && !(/^\d+$/.test(v) && +v >= 1 && +v <= 65535)) return [`${f.label}: use a port from 1 to 65535`];
			if (f.kind === 'port' && portStatus[key(f)]?.free === false) {
				const st = portStatus[key(f)];
				return [
					st.used_by.length
						? `${f.label}: port ${v} is used by ${st.used_by.join(', ')}`
						: `${f.label}: port ${v} is already in use on this server`
				];
			}
			if ((f.kind === 'user' || f.kind === 'group') && !/^\d+$/.test(v)) return [`${f.label}: use a number`];
			if (f.kind === 'time_zone' && !zones.includes(v)) return [`${f.label}: pick a time zone from the list`];
			return [];
		})
	);
	const filteredZones = $derived(
		zones.filter((z) => z.toLowerCase().includes(zoneFilter.trim().toLowerCase()))
	);

	function label(v: string) {
		return v === '' ? '(empty)' : v;
	}

	async function load() {
		loading = true;
		try {
			fields = await get<Field[]>(path);
			const s = await get<Record<string, { value: string }>>('/v1/settings');
			defaults = { tz: null, puid: null, pgid: null, lang: null, ...JSON.parse(s.global_defaults?.value || '{}') };
			original = Object.fromEntries(fields.map((f) => [key(f), f.value]));
			values = { ...original };
			if (fields.some((f) => f.kind === 'time_zone')) {
				const tz = await get<{ server: string | null; zones: string[] }>('/v1/timezones');
				zones = tz.zones;
				serverZone = tz.server;
			}
			error = '';
		} catch (e) {
			error = errorText(e);
		} finally {
			loading = false;
		}
	}
	onMount(load);

	function body(extra: Record<string, unknown>) {
		return {
			changes: changed.map((f) => ({ service: f.service, location: f.location, value: values[key(f)] })),
			...extra
		};
	}

	// Ask the server whether a changed port is free. Only the latest answer for a value is kept.
	async function checkPort(f: Field) {
		const k = key(f);
		const v = values[k];
		if (!(/^\d+$/.test(v) && +v >= 1 && +v <= 65535)) {
			delete portStatus[k];
			return;
		}
		try {
			const r = await get<PortStatus>(`/v1/ports/check?port=${v}&app=${encodeURIComponent(app.id)}`);
			if (values[k] === v) portStatus[k] = r;
		} catch {
			delete portStatus[k];
		}
	}

	async function review() {
		busy = true;
		try {
			await Promise.all(changed.filter((f) => f.kind === 'port').map(checkPort));
			if (problems.length) {
				error = '';
				return;
			}
			plan = await post<ApplyPlan>(path, body({ dry_run: true }));
			reviewing = true;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}

	async function apply() {
		reviewing = false;
		const sent = body({ message: message.trim() || `Easy Config: ${changed.map((f) => f.label).join(', ')}` });
		const done = await job.run(`Applying settings to ${app.title}`, () => post(path, sent));
		if (done?.status === 'succeeded') {
			message = '';
			await load();
		}
		onchange();
	}

	// A new random value for a secret field (hex, 32 characters).
	function makeNew(f: Field) {
		const bytes = crypto.getRandomValues(new Uint8Array(16));
		values[key(f)] = Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
		shown[key(f)] = true;
	}
</script>

<section class="card stack" aria-label="Easy settings">
	<h3>Settings</h3>
	{#if error}<div class="notice bad">{error}</div>{/if}
	{#if loading}
		<div class="muted">Loading…</div>
	{:else if fields.length === 0}
		<p class="muted small">This app has no settings Hearth knows how to show here. Use the compose file below.</p>
	{:else}
		<p class="muted small">
			Change what you need, then review. Only these settings change; the rest of the compose file stays as it is.
		</p>
		{#each fields as f (key(f))}
			<div class="field">
				<label for={key(f)}>{f.label} <span class="muted small">{f.service}</span></label>
				{#if f.help}<span class="muted small">{f.help}</span>{/if}
				{#if f.kind === 'switch'}
					<input
						id={key(f)}
						type="checkbox"
						disabled={!canChange}
						checked={values[key(f)] === 'true'}
						onchange={(e) => (values[key(f)] = e.currentTarget.checked ? 'true' : 'false')}
					/>
				{:else if f.kind === 'time_zone'}
					<input id={key(f)} bind:value={values[key(f)]} disabled={!canChange} autocomplete="off" />
					{#if canChange}
						{#if defaultFor(f) && defaultFor(f) !== values[key(f)]}
							<button class="small" onclick={() => (values[key(f)] = defaultFor(f) ?? '')}>Use default ({defaultFor(f)})</button>
						{/if}
						<input class="filter" placeholder="Search time zones" bind:value={zoneFilter} aria-label="Search time zones" />
						<select size="6" aria-label="Time zones" onchange={(e) => (values[key(f)] = e.currentTarget.value)}>
							{#if serverZone}<option class="detected" value={serverZone}>This server: {serverZone}</option>{/if}
							{#if browserZone && browserZone !== serverZone}
								<option class="detected" value={browserZone}>This browser: {browserZone}</option>
							{/if}
							{#each filteredZones as z (z)}<option value={z} selected={z === values[key(f)]}>{z}</option>{/each}
						</select>
					{/if}
				{:else if f.kind === 'secret'}
					<div class="row">
						<input
							id={key(f)}
							type={shown[key(f)] ? 'text' : 'password'}
							bind:value={values[key(f)]}
							disabled={!canChange}
							autocomplete="off"
						/>
						<button onclick={() => (shown[key(f)] = !shown[key(f)])}>{shown[key(f)] ? 'Hide' : 'Show'}</button>
						{#if canChange}<button onclick={() => makeNew(f)}>Make new</button>{/if}
					</div>
				{:else if f.kind === 'port'}
					<input
						id={key(f)}
						inputmode="numeric"
						bind:value={values[key(f)]}
						disabled={!canChange}
						oninput={() => checkPort(f)}
					/>
					{#if portStatus[key(f)] && values[key(f)] !== original[key(f)]}
						<span class="small {portStatus[key(f)].free ? 'ok-text' : 'bad-text'}">
							{portStatus[key(f)].free ? 'Free' : 'In use'}
						</span>
					{/if}
					<span class="muted small">container port {f.container}</span>
				{:else if f.kind === 'user' || f.kind === 'group'}
					<input id={key(f)} inputmode="numeric" bind:value={values[key(f)]} disabled={!canChange} />
					{#if canChange && defaultFor(f) && defaultFor(f) !== values[key(f)]}
						<button class="small" onclick={() => (values[key(f)] = defaultFor(f) ?? '')}>Use default ({defaultFor(f)})</button>
					{/if}
				{:else if f.kind === 'folder'}
					<input id={key(f)} bind:value={values[key(f)]} disabled={!canChange} class="mono" />
					{#if canChange}
						<FolderPicker value={values[key(f)]} onpick={(p) => (values[key(f)] = p)} />
					{/if}
					{#if canChange && Object.keys(defaults.folders).length}
						<select aria-label="Use a saved folder" onchange={(e) => (values[key(f)] = e.currentTarget.value)}>
							<option value="">Use a saved folder…</option>
							{#each Object.entries(defaults.folders) as [name, path] (name)}
								<option value={path}>{name}: {path}</option>
							{/each}
						</select>
					{/if}
					<span class="muted small">shown inside the app as {f.container_path}</span>
				{:else}
					<input id={key(f)} bind:value={values[key(f)]} disabled={!canChange} />
				{/if}
			</div>
		{/each}

		{#if problems.length}
			<div class="notice warn"><ul>{#each problems as p (p)}<li>{p}</li>{/each}</ul></div>
		{/if}
		{#if canChange}
			<div class="row">
				<input placeholder="What did you change? (optional, kept in History)" bind:value={message} />
			</div>
			<div class="row">
				<button onclick={() => (values = { ...original })} disabled={changed.length === 0 || busy}>Undo edits</button>
				<div class="spacer"></div>
				<button class="primary" onclick={review} disabled={changed.length === 0 || problems.length > 0 || busy || job.active}>
					{busy ? 'Checking…' : 'Review changes'}
				</button>
			</div>
		{/if}
	{/if}
</section>

<Modal title="Review settings" bind:open={reviewing} wide>
	<p>In plain words:</p>
	<ul>
		{#each changed as f (key(f))}
			<li><strong>{f.label}</strong> ({f.service}): {label(original[key(f)])} → {label(values[key(f)])}</li>
		{/each}
	</ul>
	{#if plan}
		{#if plan.errors.length}
			<div class="notice bad"><ul>{#each plan.errors as e (e)}<li>{e}</li>{/each}</ul></div>
		{/if}
		{#if plan.unchanged}
			<div class="notice">Nothing would change.</div>
		{:else if plan.compose_diff}
			<Diff text={plan.compose_diff} />
		{/if}
		{#if plan.warnings.length}
			<div class="notice warn"><ul>{#each plan.warnings as w (w)}<li>{w}</li>{/each}</ul></div>
		{/if}
	{/if}
	{#snippet actions()}
		<button onclick={() => (reviewing = false)}>Cancel</button>
		<button class="primary" onclick={apply} disabled={!plan || plan.errors.length > 0 || plan.unchanged}>Apply</button>
	{/snippet}
</Modal>

<style>
	.field {
		display: grid;
		gap: 0.3rem;
	}
	.field label {
		font-weight: 600;
	}
	.filter {
		margin-top: 0.3rem;
	}
	select {
		width: 100%;
	}
	.ok-text {
		color: var(--ok);
	}
	.bad-text {
		color: var(--bad);
	}
	.detected {
		color: var(--info);
		font-weight: 600;
	}
	ul {
		margin: 0.3rem 0 0;
		padding-left: 1.2rem;
	}
</style>
