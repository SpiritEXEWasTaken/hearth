<script lang="ts">
	// Add an app that doesn't come from the store: a program Hearth runs, a service that's already
	// on the server, or a link.
	import { goto } from '$app/navigation';
	import { get, post, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Modal from '#lib/components/Modal.svelte';
	import JobPanel from '#lib/components/JobPanel.svelte';

	type Kind = 'native' | 'service' | 'link';
	type Unit = { unit: string; active: boolean; description: string };

	let kind = $state<Kind>('native');
	let title = $state('');
	let command = $state('');
	let user = $state('');
	let workdir = $state('');
	let owner = $state(''); // whose services are listed ('' = the system's)
	let unit = $state('');
	let url = $state('');
	// Strings: a number input would hand the server numbers where text is expected.
	let port = $state('');
	let path = $state('');

	let units = $state<Unit[]>([]);
	let users = $state<string[]>([]);
	let error = $state('');
	let preview = $state<{ id: string; unit_file: string | null } | null>(null);
	let busy = $state(false);
	const job = new JobRun();

	async function loadUnits() {
		try {
			const r = await get<{ units: Unit[]; users: string[] }>(`/v1/units?user=${encodeURIComponent(owner)}`);
			units = r.units;
			users = r.users;
			if (!user) user = users[0] ?? '';
			error = '';
		} catch (e) {
			units = [];
			error = errorText(e);
		}
	}
	$effect(() => {
		if (session.isAdmin) loadUnits();
	});

	function idFrom(name: string): string {
		return name
			.toLowerCase()
			.replace(/\.service$/, '')
			.replace(/[^a-z0-9_]+/g, '-')
			.replace(/^[-_]+|-+$/g, '')
			.slice(0, 63);
	}

	function body(dry_run: boolean) {
		const web = kind === 'link' ? {} : { port: port ? Number(port) : undefined, path: path || undefined };
		const own =
			kind === 'native'
				? { exec: command.trim(), user, workdir: workdir || undefined }
				: kind === 'service'
					? { unit, user: owner || undefined }
					: { url: url.trim() };
		return { kind, id: idFrom(title || unit) || undefined, title: title || undefined, ...web, ...own, dry_run };
	}

	const complete = $derived(
		kind === 'native' ? !!(title && command && user) : kind === 'service' ? !!unit : !!(title && url)
	);

	function changed() {
		preview = null;
		error = '';
	}

	async function check() {
		busy = true;
		try {
			preview = await post('/v1/apps/add', body(true));
			error = '';
		} catch (e) {
			preview = null;
			error = errorText(e);
		} finally {
			busy = false;
		}
	}

	async function add() {
		if (!preview) return;
		const id = preview.id;
		const done = await job.run(`Adding ${title || id}`, () => post<{ job: string }>('/v1/apps/add', body(false)));
		if (done?.status === 'succeeded') {
			job.open = false;
			await goto(`/apps/${encodeURIComponent(id)}`);
		}
	}

	const kinds: { id: Kind; label: string; hint: string }[] = [
		{ id: 'native', label: 'A program', hint: 'Hearth runs it as a service and starts it after reboots.' },
		{ id: 'service', label: 'A service already here', hint: 'Show a systemd service that already runs. It isn’t changed.' },
		{ id: 'link', label: 'A link', hint: 'A tile for something Hearth doesn’t run: a router, another computer.' }
	];
</script>

<svelte:head><title>Add a web app · Hearth</title></svelte:head>

<h1>Add a web app</h1>

{#if !session.isAdmin}
	<div class="card">Only admins can add apps.</div>
{:else}
	<form
		class="card stack form"
		oninput={changed}
		onsubmit={(e) => {
			e.preventDefault();
			check();
		}}
	>
		<fieldset>
			<legend>What is it?</legend>
			{#each kinds as k (k.id)}
				<label class="check">
					<input type="radio" name="kind" value={k.id} bind:group={kind} onchange={changed} />
					<span>{k.label}<span class="hint">{k.hint}</span></span>
				</label>
			{/each}
		</fieldset>

		{#if kind === 'service'}
			<label>
				Whose services
				<select
					bind:value={owner}
					onchange={() => {
						unit = '';
						loadUnits();
					}}
				>
					<option value="">The system's</option>
					{#each users as u (u)}<option value={u}>{u}'s</option>{/each}
				</select>
			</label>
			<label>
				Service
				<select bind:value={unit}>
					<option value="">Choose a service…</option>
					{#each units as u (u.unit)}
						<option value={u.unit}>{u.unit}{u.active ? '' : ' (stopped)'} – {u.description}</option>
					{/each}
				</select>
			</label>
		{/if}

		<label>
			Name
			{#if kind === 'service'}<span class="hint">Optional.</span>{/if}
			<input bind:value={title} autocomplete="off" />
		</label>

		{#if kind === 'native'}
			<label>
				Command
				<span class="hint">The program's full path, then its arguments, e.g. /opt/music/server --port 8780</span>
				<input class="mono" bind:value={command} autocomplete="off" />
			</label>
			<label>
				Runs as
				<select bind:value={user}>
					{#each users as u (u)}<option value={u}>{u}</option>{/each}
				</select>
			</label>
			<label>
				Folder it starts in
				<span class="hint">Optional.</span>
				<input class="mono" bind:value={workdir} autocomplete="off" />
			</label>
		{/if}

		{#if kind === 'link'}
			<label>
				Address
				<input bind:value={url} placeholder="http://192.168.1.1" autocomplete="off" />
			</label>
		{:else}
			<label>
				Web page port
				<span class="hint">With a port it gets a tile on the home page. Leave empty if it has no web page.</span>
				<input inputmode="numeric" pattern="[0-9]*" bind:value={port} autocomplete="off" />
			</label>
			<label>
				Web page path
				<span class="hint">Optional, e.g. /admin</span>
				<input bind:value={path} autocomplete="off" />
			</label>
		{/if}

		{#if error}<div class="notice bad">{error}</div>{/if}

		{#if preview}
			<div class="stack" data-testid="add-preview">
				<p>It will be added as <span class="mono">{preview.id}</span>.</p>
				{#if preview.unit_file}
					<p class="small muted">Hearth will write this service file:</p>
					<pre class="log">{preview.unit_file}</pre>
				{/if}
				<button type="button" class="primary" onclick={add} disabled={job.active}>Add it</button>
			</div>
		{:else}
			<button type="submit" class="primary" disabled={!complete || busy}>Check</button>
		{/if}
	</form>
{/if}

<Modal title={job.title || 'Adding'} bind:open={job.open} wide>
	<JobPanel title="" lines={job.lines} job={job.job} error={job.error} />
	{#snippet actions()}
		<button class="primary" onclick={() => (job.open = false)} disabled={job.active}>{job.active ? 'Working…' : 'Close'}</button>
	{/snippet}
</Modal>

<style>
	.form {
		max-width: 640px;
	}
	fieldset {
		border: 1px solid var(--border);
		border-radius: var(--radius-sm);
		padding: 0.5rem 0.75rem 0.65rem;
		margin: 0;
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
	}
	legend {
		font-weight: 600;
		padding: 0 0.3rem;
	}
	label.check {
		display: flex;
		flex-direction: row;
		gap: 0.55rem;
		align-items: flex-start;
	}
	label.check input {
		width: auto;
		margin-top: 0.2rem;
		flex: none;
	}
	.hint {
		display: block;
		font-weight: 400;
		color: var(--text-muted);
		font-size: 0.8rem;
	}
	p {
		margin: 0;
	}
	.log {
		max-height: 320px;
		font-size: 0.78rem;
	}
</style>
