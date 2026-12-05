<script lang="ts">
	import { onMount } from 'svelte';
	import { get, post, put, errorText } from '#lib/api.ts';
	import { session } from '#lib/session.svelte.ts';
	import type { JobRun } from '#lib/components/jobrun.svelte.ts';
	import { bytes, ago } from '#lib/format.ts';
	import Modal from '#lib/components/Modal.svelte';

	type CheckItem = { id: string; text: string };
	type Check = {
		id: string;
		title: string;
		status: 'ok' | 'warn' | 'problem' | 'unknown';
		summary: string;
		hint: string | null;
		items?: CheckItem[];
	};
	type Item = { name: string; description: string; bytes: number };
	type Schedule = {
		enabled: boolean;
		day: string;
		time: string;
		unused: boolean;
		next_local: string | null;
		last_run: { at: number; removed: number; freed_bytes: number; by: string } | null;
	};
	type Report = { checks: Check[]; cleanup: { items: Item[]; total_bytes: number; keep: number }; schedule: Schedule };

	let { job }: { job: JobRun } = $props();
	let report = $state<Report | null>(null);
	let error = $state('');
	let info = $state('');
	let busy = $state(false);
	let previewOpen = $state(false);
	let preview = $state<{ would_remove: Item[]; total_bytes: number } | null>(null);
	let unused = $state(false);
	let day = $state('sun');
	let time = $state('03:30');

	const DAYS = [
		['mon', 'Monday'],
		['tue', 'Tuesday'],
		['wed', 'Wednesday'],
		['thu', 'Thursday'],
		['fri', 'Friday'],
		['sat', 'Saturday'],
		['sun', 'Sunday']
	];
	const WORD = { ok: 'OK', warn: 'Worth a look', problem: 'Problem', unknown: 'Unknown' };
	const TONE = { ok: 'ok', warn: 'warn', problem: 'bad', unknown: '' };

	async function load() {
		try {
			report = await get<Report>('/v1/doctor');
			day = report.schedule.day;
			time = report.schedule.time;
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	async function markFixed(body: { ids?: string[]; all?: boolean }) {
		error = '';
		info = '';
		busy = true;
		try {
			await post('/v1/doctor/fixed', body);
			info = 'Marked as fixed.';
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
			await load();
		}
	}

	async function openPreview() {
		error = '';
		info = '';
		busy = true;
		try {
			preview = await post('/v1/doctor/cleanup', { unused, dry_run: true });
			previewOpen = true;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}

	async function runCleanup() {
		previewOpen = false;
		const done = await job.run('Cleaning up Docker', () => post('/v1/doctor/cleanup', { unused }));
		if (done?.status === 'succeeded') info = 'Cleanup finished.';
		await load();
	}

	async function saveSchedule(body: unknown, done = '') {
		error = '';
		info = '';
		busy = true;
		try {
			await put('/v1/doctor/schedule', body);
			info = done;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
			await load();
		}
	}
</script>

<div class="stack">
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	{#if info}<div class="notice ok" role="status">{info}</div>{/if}

	<section class="card stack">
		<div class="row">
			<h2>Checks</h2>
			<div class="spacer"></div>
			<button class="small" onclick={load}>Check again</button>
		</div>
		{#if report}
			<ul class="checks">
				{#each report.checks as c (c.id)}
					<li data-check={c.id} data-status={c.status}>
						<div>
							<b>{c.title}</b>
							<span class="badge {TONE[c.status]}">{WORD[c.status]}</span>
						</div>
						<div class="small">{c.summary}</div>
						{#if c.hint}<div class="muted small">{c.hint}</div>{/if}
						{#if c.items?.length}
							<ul class="fails" data-testid="failure-items">
								{#each c.items as it (it.id)}
									<li data-item={it.id}>
										<span class="small">{it.text}</span>
										{#if session.isAdmin}
											<button class="small" data-testid="mark-fixed" onclick={() => markFixed({ ids: [it.id] })} disabled={busy}>
												Mark as fixed
											</button>
										{/if}
									</li>
								{/each}
							</ul>
							{#if session.isAdmin && c.items.length > 1}
								<button class="small" data-testid="mark-all-fixed" onclick={() => markFixed({ all: true })} disabled={busy}>
									Mark all as fixed
								</button>
							{/if}
						{/if}
					</li>
				{/each}
			</ul>
		{:else if !error}
			<span class="muted">Checking…</span>
		{/if}
	</section>

	{#if report}
		<section class="card stack" data-testid="cleanup">
			<h2>Docker cleanup</h2>
			<p class="muted small">
				Removes old rollback images (Hearth keeps {report.cleanup.keep} per app) and images nobody uses. Anything an app is
				using is never touched. You always see what goes before it goes.
			</p>
			<div data-testid="cleanup-summary">
				{#if report.cleanup.items.length === 0}
					Nothing to clean up.
				{:else}
					{report.cleanup.items.length} image{report.cleanup.items.length === 1 ? '' : 's'} could go, freeing about
					<b>{bytes(report.cleanup.total_bytes)}</b>.
				{/if}
			</div>
			<label class="check">
				<input type="checkbox" data-testid="cleanup-unused" bind:checked={unused} />
				<span>Also remove tagged images that no app uses</span>
			</label>
			<div class="row">
				<button class="primary" data-testid="cleanup-preview" onclick={openPreview} disabled={busy || !session.isAdmin}>
					Preview and clean up…
				</button>
			</div>

			<h3>Weekly cleanup</h3>
			<label class="check">
				<input
					type="checkbox"
					data-testid="schedule-enabled"
					checked={report.schedule.enabled}
					disabled={busy || !session.isAdmin}
					onchange={(e) => saveSchedule({ enabled: e.currentTarget.checked })}
				/>
				<span>Clean up once a week</span>
			</label>
			<form
				class="row times"
				onsubmit={(e) => {
					e.preventDefault();
					saveSchedule({ day, time, unused }, 'Schedule saved.');
				}}
			>
				<label>
					Day
					<select data-testid="schedule-day" bind:value={day} disabled={!session.isAdmin}>
						{#each DAYS as [id, name] (id)}<option value={id}>{name}</option>{/each}
					</select>
				</label>
				<label>
					At
					<input type="time" data-testid="schedule-time" bind:value={time} required disabled={!session.isAdmin} />
				</label>
				<button class="small" type="submit" disabled={busy || !session.isAdmin}>Save (includes the box above)</button>
			</form>
			<div class="small" data-testid="schedule-status">
				{#if report.schedule.enabled && report.schedule.next_local}
					Next cleanup: <b>{report.schedule.next_local}</b> (server time){report.schedule.unused ? ', including unused images' : ''}.
				{:else}
					<span class="badge">Off</span>
				{/if}
				{#if report.schedule.last_run}
					Last cleanup {ago(report.schedule.last_run.at)}: removed {report.schedule.last_run.removed}, freed about
					{bytes(report.schedule.last_run.freed_bytes)}.
				{/if}
			</div>
		</section>
	{/if}
</div>

<Modal title="Clean up Docker?" bind:open={previewOpen} wide>
	{#if preview && preview.would_remove.length === 0}
		<p>Nothing to remove.</p>
	{:else if preview}
		<p>
			These {preview.would_remove.length} image{preview.would_remove.length === 1 ? '' : 's'} will be removed, freeing about
			<b>{bytes(preview.total_bytes)}</b>:
		</p>
		<ul class="items" data-testid="preview-list">
			{#each preview.would_remove as i (i.name)}
				<li>{i.description} <span class="muted small">{i.bytes ? bytes(i.bytes) : ''}</span></li>
			{/each}
		</ul>
	{/if}
	{#snippet actions()}
		<button onclick={() => (previewOpen = false)}>Cancel</button>
		<button class="primary" data-testid="cleanup-confirm" onclick={runCleanup} disabled={!preview || preview.would_remove.length === 0}>
			Remove them
		</button>
	{/snippet}
</Modal>

<style>
	.checks {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 0.8rem;
	}
	.fails {
		list-style: none;
		margin: 0.4rem 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 0.3rem;
	}
	.fails li {
		display: flex;
		align-items: center;
		gap: 0.6rem;
		flex-wrap: wrap;
	}
	.items {
		max-height: 18rem;
		overflow: auto;
		padding-left: 1.2rem;
	}
	.check {
		display: flex;
		gap: 0.6rem;
		align-items: flex-start;
		font-weight: 400;
	}
	.times {
		align-items: flex-end;
	}
	h3 {
		margin: 0.6rem 0 0;
	}
</style>
