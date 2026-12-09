<script lang="ts">
	import { onMount } from 'svelte';
	import { get, post, del, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import { JobRun } from '#lib/components/jobrun.svelte.ts';
	import { bytes } from '#lib/format.ts';
	import Modal from '#lib/components/Modal.svelte';
	import JobPanel from '#lib/components/JobPanel.svelte';

	type Restic = { installed: boolean; version?: string | null; path?: string | null; error?: string | null };
	type Target = { id: string; title: string; kind: string; path: string; created_at: number; has_secret: boolean };
	type Status = { restic: Restic; targets: Target[]; apps: { id: string; title: string }[]; exclude: string[] };
	type Snap = {
		id: string;
		short_id: string;
		time: string;
		hostname: string | null;
		app: string | null;
		file: string | null;
		tags: string[];
	};
	type Snaps = { target: Target; snapshots: Snap[] };
	type ScanApp = { app: string; bytes?: number; excluded?: string[]; error?: string };

	const job = new JobRun();

	let status = $state<Status | null>(null);
	let error = $state('');
	let info = $state('');
	let busy = $state('');

	// add target
	let addOpen = $state(false);
	let addTitle = $state('');
	let addKind = $state<'local' | 'b2'>('local');
	let addPath = $state('');
	let addAccount = $state('');
	let addKey = $state('');
	let addError = $state('');
	let passwordShow = $state<{ title: string; password: string } | null>(null);
	let pwOpen = $state(false);

	// selection and sizes
	let selected = $state<Record<string, boolean>>({});
	let sizes = $state<Record<string, number>>({});
	let scanErrors = $state<Record<string, string>>({});

	// snapshots and restore
	let target = $state('');
	let snaps = $state<Snap[]>([]);
	let snapsLoading = $state(false);
	let snapsLoaded = $state(false);
	let snapsError = $state('');
	let restoreFor = $state<Snap | null>(null);
	let restoreOpen = $state(false);
	let restoreApp = $state('');
	let restoreError = $state('');
	let forgetFor = $state<Snap | null>(null);
	let forgetOpen = $state(false);

	const apps = $derived(status?.apps ?? []);
	const targets = $derived(status?.targets ?? []);
	const chosen = $derived(apps.filter((a) => selected[a.id]));
	const chosenBytes = $derived(chosen.reduce((n, a) => n + (sizes[a.id] ?? 0), 0));
	const allOn = $derived(apps.length > 0 && chosen.length === apps.length);
	const canEdit = $derived(session.isAdmin);

	async function load() {
		error = '';
		try {
			status = await get<Status>('/v1/offbox');
			if (!target && targets.length) target = targets[0].id;
			if (apps.length && Object.keys(selected).length === 0) {
				selected = Object.fromEntries(apps.map((a) => [a.id, true]));
			}
			if (target) void loadSnaps();
		} catch (e) {
			error = errorText(e);
		}
	}

	async function loadSnaps() {
		if (!target) {
			snaps = [];
			return;
		}
		snapsError = '';
		snapsLoading = true;
		try {
			const r = await get<Snaps>(`/v1/offbox/snapshots?target=${encodeURIComponent(target)}`);
			snaps = r.snapshots;
		} catch (e) {
			snapsError = errorText(e);
			snaps = [];
		} finally {
			snapsLoading = false;
			snapsLoaded = true;
		}
	}

	onMount(load);

	function toggleAll() {
		const on = !allOn;
		selected = Object.fromEntries(apps.map((a) => [a.id, on]));
	}

	async function scan() {
		busy = 'scan';
		error = '';
		scanErrors = {};
		try {
			const ids = chosen.length ? chosen.map((a) => a.id) : apps.map((a) => a.id);
			const r = await post<{ apps: ScanApp[] }>('/v1/offbox/scan', { apps: ids });
			const next: Record<string, number> = { ...sizes };
			const errs: Record<string, string> = {};
			for (const a of r.apps) {
				if (a.error) errs[a.app] = a.error;
				else next[a.app] = a.bytes ?? 0;
			}
			sizes = next;
			scanErrors = errs;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = '';
		}
	}

	async function addTarget() {
		addError = '';
		if (!addTitle.trim()) {
			addError = 'Give the target a name.';
			return;
		}
		if (!addPath.trim()) {
			addError = addKind === 'b2' ? 'Give the bucket, e.g. hearth-backups or hearth-backups:jarvis.' : 'Give the folder on this server.';
			return;
		}
		busy = 'add';
		try {
			const body: Record<string, string> = { title: addTitle.trim(), kind: addKind, path: addPath.trim() };
			if (addKind === 'b2') {
				body.account_id = addAccount.trim();
				body.key = addKey.trim();
			}
			const r = await post<{ target: Target; password: string }>('/v1/offbox/targets', body);
			addOpen = false;
			addTitle = '';
			addPath = '';
			addAccount = '';
			addKey = '';
			passwordShow = { title: r.target.title, password: r.password };
			pwOpen = true;
			target = r.target.id;
			info = '';
			await load();
		} catch (e) {
			addError = errorText(e);
		} finally {
			busy = '';
		}
	}

	async function removeTarget(t: Target) {
		if (!confirm(`Forget “${t.title}”? The backups already in the repository are kept.`)) return;
		busy = `remove-${t.id}`;
		error = '';
		try {
			await del(`/v1/offbox/targets/${encodeURIComponent(t.id)}`);
			if (target === t.id) {
				target = '';
				snaps = [];
			}
			await load();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = '';
		}
	}

	async function testTarget(t: Target) {
		busy = `test-${t.id}`;
		error = '';
		info = '';
		try {
			const r = await post<{ created: boolean; snapshots: number }>(
				`/v1/offbox/targets/${encodeURIComponent(t.id)}/test`
			);
			info = `“${t.title}” works. ${r.created ? 'The repository was created. ' : ''}It holds ${r.snapshots} snapshot(s).`;
			if (target === t.id) await loadSnaps();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = '';
		}
	}

	async function runBackup() {
		const id = target || targets[0]?.id;
		if (!id) {
			error = 'Add a target first.';
			return;
		}
		const names = chosen.length ? chosen.map((a) => a.id) : undefined;
		await job.run(`Backing up ${chosen.length || apps.length} app(s)`, () =>
			post<{ job: string }>('/v1/offbox/run', { target: id, apps: names })
		);
		await loadSnaps();
	}

	function askRestore(s: Snap) {
		restoreError = '';
		restoreFor = s;
		restoreApp = s.app ?? '';
		restoreOpen = true;
	}

	async function restore() {
		if (!restoreFor || !restoreApp) return;
		restoreError = '';
		await job.run(`Restoring ${restoreApp}`, () =>
			post<{ job: string }>('/v1/offbox/restore', {
				target,
				snapshot: restoreFor?.id,
				app: restoreApp
			})
		);
		restoreOpen = false;
	}

	function askForget(s: Snap) {
		forgetFor = s;
		forgetOpen = true;
	}

	async function forgetSnap() {
		const s = forgetFor;
		if (!s) return;
		forgetOpen = false;
		await job.run(`Deleting snapshot ${s.short_id}`, () =>
			post<{ job: string }>('/v1/offbox/forget', { target, snapshot: s.id })
		);
		await loadSnaps();
	}

	async function installRestic() {
		await job.run('Installing restic', () =>
			post<{ job: string }>('/v1/packages/install', { names: ['restic'], backend: 'native' })
		);
		await load();
	}

	async function copyPassword() {
		if (!passwordShow) return;
		try {
			await navigator.clipboard.writeText(passwordShow.password);
			info = 'Password copied. Store it somewhere safe before closing this box.';
		} catch {
			/* the user can select it by hand */
		}
	}

	function when(t: string): string {
		const d = new Date(t);
		return isNaN(d.getTime()) ? t : d.toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
	}
</script>

<svelte:head><title>Backups · Hearth</title></svelte:head>

<h1 class="title">Backups</h1>
<p class="muted">
	Encrypted snapshots of each app's settings and databases, copied to another disk or to the cloud. Media
	libraries are left out; the local backup folders Hearth already keeps work as before.
</p>

{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
{#if info}<div class="notice ok" role="status">{info}</div>{/if}

<section class="card stack" data-testid="offbox-restic">
	<div class="row">
		<div>
			<h2>restic</h2>
			{#if !status}
				<p class="muted">Checking…</p>
			{:else if status.restic.installed}
				<p class="muted small">Version {status.restic.version} · {status.restic.path}</p>
			{:else}
				<p class="muted">The program that makes the encrypted snapshots isn't installed yet.</p>
			{/if}
		</div>
		<div class="spacer"></div>
		{#if status && !status.restic.installed}
			<button class="primary" onclick={installRestic} disabled={job.active || !canEdit} data-testid="install-restic">
				Install restic
			</button>
		{/if}
	</div>
	{#if status && !status.restic.installed && status.restic.error}
		<p class="muted small">{status.restic.error}</p>
	{/if}
</section>

{#if job.active || job.job || job.error}
	<section class="card">
		<JobPanel title={job.title} lines={job.lines} job={job.job} error={job.error} />
	</section>
{/if}

<section class="card stack" data-testid="offbox-targets">
	<div class="row">
		<h2>Where the backups go</h2>
		<div class="spacer"></div>
		<button onclick={() => (addOpen = true)} disabled={!canEdit} data-testid="add-target">Add a target</button>
	</div>
	{#if !status}
		<p class="muted">Loading…</p>
	{:else if targets.length === 0}
		<p class="muted">No target yet. Add a folder on another disk, or a Backblaze B2 bucket.</p>
	{:else}
		<ul class="targets">
			{#each targets as t (t.id)}
				<li class="row">
					<div>
						<strong>{t.title}</strong>
						<div class="muted small">
							{t.kind === 'b2' ? 'Backblaze B2' : 'Local folder'} · {t.path}
						</div>
					</div>
					<div class="spacer"></div>
					<button class="ghost" onclick={() => testTarget(t)} disabled={!!busy || !canEdit} data-testid={`test-${t.id}`}>
						{busy === `test-${t.id}` ? 'Checking…' : 'Test'}
					</button>
					<button class="ghost" onclick={() => removeTarget(t)} disabled={!!busy || !canEdit} aria-label="Forget target">
						Forget
					</button>
				</li>
			{/each}
		</ul>
	{/if}
	{#if status?.exclude.length}
		<p class="muted small">Left out of every off-box backup: {status.exclude.join(', ')}</p>
	{/if}
</section>

<section class="card stack" data-testid="offbox-apps">
	<div class="row">
		<h2>What to back up</h2>
		<div class="spacer"></div>
		<button class="ghost" onclick={scan} disabled={!!busy || apps.length === 0}>
			{busy === 'scan' ? 'Measuring…' : 'Show sizes'}
		</button>
	</div>
	{#if !status}
		<p class="muted">Loading…</p>
	{:else if apps.length === 0}
		<p class="muted">There are no Docker Compose apps to back up.</p>
	{:else}
		<div class="row">
			<label class="check"><input type="checkbox" checked={allOn} onchange={toggleAll} /> All apps</label>
			<div class="spacer"></div>
			<span class="muted small">
				{chosen.length} selected{#if chosenBytes} · about {bytes(chosenBytes)}{/if}
			</span>
		</div>
		<ul class="apps">
			{#each apps as a (a.id)}
				<li>
					<label class="check">
						<input type="checkbox" bind:checked={selected[a.id]} />
						<span>{a.title}</span>
					</label>
					<span class="spacer"></span>
					{#if scanErrors[a.id]}
						<span class="muted small bad-text" title={scanErrors[a.id]}>size unknown</span>
					{:else if sizes[a.id] !== undefined}
						<span class="muted small">{bytes(sizes[a.id])}</span>
					{/if}
				</li>
			{/each}
		</ul>
		<div class="row">
			<button
				class="primary"
				onclick={runBackup}
				disabled={job.active || !status?.restic.installed || targets.length === 0 || chosen.length === 0}
				data-testid="backup-now"
			>
				Back up now
			</button>
			<span class="muted small">Each app stops briefly, is uploaded, then starts again.</span>
		</div>
	{/if}
</section>

<section class="card stack" data-testid="offbox-snapshots">
	<div class="row">
		<h2>Snapshots</h2>
		<div class="spacer"></div>
		{#if targets.length > 1}
			<select bind:value={target} onchange={() => void loadSnaps()} aria-label="Target">
				{#each targets as t (t.id)}<option value={t.id}>{t.title}</option>{/each}
			</select>
		{/if}
		<button class="ghost" onclick={() => void loadSnaps()} disabled={!target || snapsLoading}>
			{snapsLoading ? 'Loading…' : 'Refresh'}
		</button>
	</div>
	{#if snapsError}<div class="notice bad">{snapsError}</div>{/if}
	{#if !status}
		<p class="muted">Loading…</p>
	{:else if targets.length === 0}
		<p class="muted">Add a target to see its snapshots.</p>
	{:else if snaps.length === 0 && (snapsLoading || !snapsLoaded)}
		<p class="muted">Asking the target for its snapshots…</p>
	{:else if snaps.length === 0}
		<p class="muted">No snapshots yet.</p>
	{:else}
		<ul class="snaps">
			{#each snaps as s (s.id)}
				<li class="row">
					<div>
						<strong>{s.app ?? 'Unknown app'}</strong>
						<div class="muted small">{when(s.time)} · {s.file ?? 'no file name'}</div>
					</div>
					<div class="spacer"></div>
					<button onclick={() => askRestore(s)} disabled={job.active || !canEdit || !s.app} data-testid={`restore-${s.short_id}`}>
						Restore
					</button>
					<button class="ghost danger" onclick={() => askForget(s)} disabled={job.active || !canEdit} data-testid={`forget-${s.short_id}`}>
						Delete
					</button>
				</li>
			{/each}
		</ul>
	{/if}
</section>

<Modal title="Add a backup target" bind:open={addOpen}>
	<div class="stack">
		{#if addError}<div class="notice bad" role="alert">{addError}</div>{/if}
		<label class="stack">
			<span class="small muted">Name</span>
			<input bind:value={addTitle} placeholder="External disk" data-testid="target-title" />
		</label>
		<label class="stack">
			<span class="small muted">Kind</span>
			<select bind:value={addKind}>
				<option value="local">A folder on another disk</option>
				<option value="b2">Backblaze B2</option>
			</select>
		</label>
		<label class="stack">
			<span class="small muted">{addKind === 'b2' ? 'Bucket (and optional folder)' : 'Folder on this server'}</span>
			<input bind:value={addPath} placeholder={addKind === 'b2' ? 'hearth-backups:jarvis' : '/mnt/usb/hearth'} data-testid="target-path" />
		</label>
		{#if addKind === 'b2'}
			<label class="stack">
				<span class="small muted">Application Key ID</span>
				<input bind:value={addAccount} autocomplete="off" data-testid="target-account" />
			</label>
			<label class="stack">
				<span class="small muted">Application Key</span>
				<input type="password" bind:value={addKey} autocomplete="new-password" data-testid="target-key" />
			</label>
			<p class="muted small">
				Make a bucket and a key with access to it in the Backblaze B2 console. The key is stored root-only on this
				server and never shown again.
			</p>
		{/if}
		<p class="muted small">
			Hearth makes a random restic password for this target and shows it once. Keep it in a password manager: restoring
			needs it.
		</p>
	</div>
	{#snippet actions()}
		<button onclick={() => (addOpen = false)}>Cancel</button>
		<button class="primary" onclick={addTarget} disabled={busy === 'add'} data-testid="target-save">
			{busy === 'add' ? 'Adding…' : 'Add target'}
		</button>
	{/snippet}
</Modal>

<Modal title="Save the backup password" bind:open={pwOpen} wide>
	{#if passwordShow && pwOpen}
		<div class="stack">
			<div class="notice warn">
				This is the only time Hearth shows this password. Without it, nobody can restore these backups, not even
				Hearth.
			</div>
			<p>Target: <strong>{passwordShow.title}</strong></p>
			<pre class="password" data-testid="target-password">{passwordShow.password}</pre>
			<div class="row">
				<button onclick={copyPassword}>Copy</button>
				<div class="spacer"></div>
				<button class="primary" onclick={() => { pwOpen = false; passwordShow = null; }} data-testid="password-done">
					I saved it
				</button>
			</div>
		</div>
	{/if}
</Modal>

<Modal title="Delete this snapshot?" bind:open={forgetOpen}>
	{#if forgetFor}
		<p>
			Snapshot <strong>{forgetFor.short_id}</strong> of <strong>{forgetFor.app ?? 'an unknown app'}</strong> from
			{when(forgetFor.time)} will be deleted from the target for good. Other snapshots aren't affected.
		</p>
	{/if}
	{#snippet actions()}
		<button onclick={() => (forgetOpen = false)}>Cancel</button>
		<button class="danger" onclick={forgetSnap} disabled={job.active} data-testid="forget-confirm">Delete it</button>
	{/snippet}
</Modal>

<Modal title="Restore this snapshot?" bind:open={restoreOpen} wide>
	{#if restoreFor}
		<div class="stack">
			{#if restoreError}<div class="notice bad">{restoreError}</div>{/if}
			<p>
				<strong>{restoreApp}</strong> will stop, its current data will be moved aside (not deleted), and the data from
				this snapshot restored. Then it starts again.
			</p>
			<p class="muted small">Snapshot {restoreFor.short_id} from {when(restoreFor.time)}.</p>
		</div>
	{/if}
	{#snippet actions()}
		<button onclick={() => (restoreOpen = false)}>Cancel</button>
		<button class="primary" onclick={restore} disabled={job.active} data-testid="restore-confirm">Restore it</button>
	{/snippet}
</Modal>

<style>
	.targets,
	.apps,
	.snaps {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
	}
	.targets li,
	.apps li,
	.snaps li {
		padding: 0.55rem 0;
		border-bottom: 1px solid var(--line, #ddd3);
		gap: 0.6rem;
	}
	.targets li:last-child,
	.apps li:last-child,
	.snaps li:last-child {
		border-bottom: 0;
	}
	.apps li {
		display: flex;
		align-items: center;
	}
	.check {
		display: flex;
		align-items: center;
		gap: 0.5rem;
		font-weight: 400;
	}
	.spacer {
		flex: 1;
	}
	.password {
		font-size: 1.05rem;
		letter-spacing: 0.04em;
		user-select: all;
		padding: 0.7rem;
		background: var(--panel, #eee2);
		border-radius: 6px;
		word-break: break-all;
	}
	.bad-text {
		color: var(--bad, #c33);
	}
</style>
