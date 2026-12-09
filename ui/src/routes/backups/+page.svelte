<script lang="ts">
	import { onMount } from 'svelte';
	import { get, post, put, del, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import { JobRun } from '#lib/components/jobrun.svelte.ts';
	import { bytes } from '#lib/format.ts';
	import Modal from '#lib/components/Modal.svelte';
	import JobPanel from '#lib/components/JobPanel.svelte';

	type Restic = { installed: boolean; version?: string | null; path?: string | null; error?: string | null };
	type Target = { id: string; title: string; kind: string; path: string; created_at: number; has_secret: boolean };
	type Builtin = { app_name: string; steps: string[]; docs?: string | null };
	type OffApp = { id: string; title: string; builtin_backup?: Builtin | null };
	type Status = { restic: Restic; targets: Target[]; apps: OffApp[]; exclude: string[] };
	type Schedule = {
		enabled: boolean;
		day: string;
		time: string;
		target: string | null;
		apps: string[];
		last_run: { at: number; ok: boolean | null; error?: string } | null;
		next_local: string | null;
	};
	const DAYS: [string, string][] = [
		['daily', 'Every day'],
		['mon', 'Mondays'],
		['tue', 'Tuesdays'],
		['wed', 'Wednesdays'],
		['thu', 'Thursdays'],
		['fri', 'Fridays'],
		['sat', 'Saturdays'],
		['sun', 'Sundays']
	];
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
	// the apps' own backups, shown after a backup
	let builtinFor = $state<OffApp[]>([]);
	let builtinOpen = $state(false);
	// schedule
	let sched = $state<Schedule | null>(null);
	let schedDay = $state('daily');
	let schedTime = $state('03:00');
	let schedOnlyChosen = $state(false);
	let schedBusy = $state(false);
	let schedMsg = $state('');

	/** "[2/5] Home Assistant (homeassistant)" lines and "  40% uploaded" from the running backup. */
	const progress = $derived.by(() => {
		if (!job.active || !job.title.startsWith('Backing up')) return null;
		let n = 0,
			total = 0,
			name = '',
			pct = 0,
			stage = 'Stopping and copying';
		for (const l of job.lines) {
			const m = /^\[(\d+)\/(\d+)\] (.+) \([^)]*\)$/.exec(l);
			if (m) {
				n = +m[1];
				total = +m[2];
				name = m[3];
				pct = 0;
				stage = 'Stopping and copying';
				continue;
			}
			const u = /(\d+)% uploaded/.exec(l);
			if (u) {
				pct = +u[1];
				stage = 'Uploading';
			} else if (/uploading .* MiB/.test(l)) stage = 'Uploading';
			else if (/upload complete/.test(l)) {
				pct = 100;
				stage = 'Saving the snapshot';
			}
		}
		if (!total) return null;
		// Copying counts as the first half of each app, uploading as the second.
		const part = stage === 'Stopping and copying' ? 0.1 : 0.5 + pct / 200;
		return { n, total, name, stage, pct, value: Math.min(1, (n - 1 + part) / total) };
	});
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

	async function loadSchedule() {
		try {
			sched = await get<Schedule>('/v1/offbox/schedule');
			schedDay = sched.day;
			schedTime = sched.time;
			schedOnlyChosen = sched.apps.length > 0;
			if (sched.apps.length && apps.length) {
				selected = Object.fromEntries(apps.map((a) => [a.id, sched!.apps.includes(a.id)]));
			}
		} catch {
			sched = null;
		}
	}

	async function saveSchedule(body: Record<string, unknown>, msg = '') {
		schedBusy = true;
		schedMsg = '';
		try {
			sched = await put<Schedule>('/v1/offbox/schedule', body);
			schedMsg = msg;
		} catch (e) {
			schedMsg = errorText(e);
		} finally {
			schedBusy = false;
		}
	}

	onMount(async () => {
		await load();
		await loadSchedule();
	});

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
		const picked = chosen.length ? chosen : apps;
		const done = await job.run(`Backing up ${picked.length} app(s)`, () =>
			post<{ job: string }>('/v1/offbox/run', { target: id, apps: picked.map((a) => a.id) })
		);
		await loadSnaps();
		if (done?.status === 'succeeded') {
			builtinFor = picked.filter((a) => a.builtin_backup);
			builtinOpen = builtinFor.length > 0;
		}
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

{#if progress}
	<section class="card stack" data-testid="offbox-progress">
		<div class="row">
			<strong>Backing up {progress.name}</strong>
			<div class="spacer"></div>
			<span class="muted small">app {progress.n} of {progress.total}</span>
		</div>
		<div class="bar" role="progressbar" aria-valuemin="0" aria-valuemax="100" aria-valuenow={Math.round(progress.value * 100)}>
			<div style={`width: ${Math.round(progress.value * 100)}%`}></div>
		</div>
		<span class="muted small">
			{progress.stage}{progress.stage === 'Uploading' && progress.pct ? ` · ${progress.pct}%` : ''} · {Math.round(progress.value * 100)}% in all
		</span>
	</section>
{/if}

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

<section class="card stack" data-testid="offbox-schedule">
	<h2>Automatic backups</h2>
	{#if !sched}
		<p class="muted">Loading…</p>
	{:else}
		<label class="check">
			<input
				type="checkbox"
				checked={sched.enabled}
				disabled={schedBusy || !canEdit || targets.length === 0}
				onchange={(e) => saveSchedule({ enabled: e.currentTarget.checked })}
				data-testid="offbox-schedule-enabled"
			/>
			<span>Back up automatically</span>
		</label>
		<form
			class="row wrap"
			onsubmit={(e) => {
				e.preventDefault();
				void saveSchedule(
					{
						day: schedDay,
						time: schedTime,
						target: target,
						apps: schedOnlyChosen ? chosen.map((a) => a.id) : []
					},
					'Schedule saved.'
				);
			}}
		>
			<label>
				When
				<select bind:value={schedDay} disabled={!canEdit}>
					{#each DAYS as [id, name] (id)}<option value={id}>{name}</option>{/each}
				</select>
			</label>
			<label>
				At
				<input type="time" bind:value={schedTime} required disabled={!canEdit} />
			</label>
			<label>
				Apps
				<select bind:value={schedOnlyChosen} disabled={!canEdit}>
					<option value={false}>All apps (new ones too)</option>
					<option value={true}>Only the {chosen.length} checked above</option>
				</select>
			</label>
			<button class="small" type="submit" disabled={schedBusy || !canEdit || (schedOnlyChosen && chosen.length === 0)}>
				Save
			</button>
		</form>
		{#if schedMsg}<p class="small">{schedMsg}</p>{/if}
		<p class="small" data-testid="offbox-schedule-status">
			{#if sched.enabled && sched.next_local}
				Next backup: <b>{sched.next_local}</b> (server time), {sched.apps.length ? `${sched.apps.length} app(s)` : 'all apps'}.
			{:else}
				<span class="badge">Off</span>
			{/if}
			{#if sched.last_run}
				Last scheduled backup {new Date(sched.last_run.at * 1000).toLocaleString()}:
				{#if sched.last_run.ok === null}running{:else if sched.last_run.ok}worked{:else}<span class="bad-text">failed{sched.last_run.error ? ` (${sched.last_run.error})` : ''}</span>{/if}.
			{/if}
		</p>
		<p class="muted small">Apps stop briefly while they're copied, so pick a quiet time. A failed run sends a notification.</p>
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

<Modal title="Also make the apps' own backups" bind:open={builtinOpen} wide>
	<div class="stack" data-testid="builtin-backups">
		<p>
			The off-box backup is done. These apps also have a backup feature of their own: a second copy made their way is
			easy to restore on a new server, even without Hearth.
		</p>
		{#each builtinFor as a (a.id)}
			{#if a.builtin_backup}
				<div>
					<h3>{a.title}</h3>
					<ol>
						{#each a.builtin_backup.steps as step, i (i)}<li>{step}</li>{/each}
					</ol>
					{#if a.builtin_backup.docs}
						<a href={a.builtin_backup.docs} target="_blank" rel="noopener noreferrer">{a.builtin_backup.app_name}'s guide</a>
					{/if}
				</div>
			{/if}
		{/each}
	</div>
	{#snippet actions()}
		<button class="primary" onclick={() => (builtinOpen = false)}>Got it</button>
	{/snippet}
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
	.wrap {
		flex-wrap: wrap;
	}
	.bar {
		height: 0.6rem;
		border-radius: 999px;
		background: var(--line, #ddd3);
		overflow: hidden;
	}
	.bar > div {
		height: 100%;
		background: var(--accent);
		transition: width 0.4s ease;
	}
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
