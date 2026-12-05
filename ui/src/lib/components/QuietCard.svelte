<script lang="ts">
	import { onMount } from 'svelte';
	import { get, put, post, errorText } from '#lib/api.ts';
	import { ago } from '#lib/format.ts';

	type Schedule = {
		timezone: string;
		now_local: string;
		weekday: string;
		quiet: {
			enabled: boolean;
			from: string;
			to: string;
			silent_urgent: boolean;
			active: boolean;
			held: number;
			urgent_events: string[];
		};
		digest: {
			enabled: boolean;
			day: string;
			time: string;
			next_at: number | null;
			next_local: string | null;
			last_sent_at: number | null;
		};
	};
	type EventInfo = { id: string; label: string };

	const DAYS = [
		['mon', 'Monday'],
		['tue', 'Tuesday'],
		['wed', 'Wednesday'],
		['thu', 'Thursday'],
		['fri', 'Friday'],
		['sat', 'Saturday'],
		['sun', 'Sunday']
	];

	let s = $state<Schedule | null>(null);
	let labels = $state<Record<string, string>>({});
	let from = $state('22:00');
	let to = $state('07:00');
	let day = $state('sun');
	let time = $state('09:00');
	let error = $state('');
	let info = $state('');
	let busy = $state(false);

	function adopt(v: Schedule) {
		s = v;
		from = v.quiet.from;
		to = v.quiet.to;
		day = v.digest.day;
		time = v.digest.time;
	}

	async function load() {
		try {
			adopt(await get<Schedule>('/v1/notify/schedule'));
			const ev = await get<EventInfo[]>('/v1/notify/events');
			labels = Object.fromEntries(ev.map((e) => [e.id, e.label]));
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	async function change(path: string, body: unknown, done = '') {
		error = '';
		info = '';
		busy = true;
		try {
			adopt(await put<Schedule>(path, body));
			info = done;
		} catch (e) {
			error = errorText(e);
			await load();
		} finally {
			busy = false;
		}
	}

	async function sendNow() {
		error = '';
		info = '';
		busy = true;
		try {
			const r = await post<{ sent_within_secs: number }>('/v1/notify/digest/send', {});
			info = `Digest sent to the queue; it arrives within ${r.sent_within_secs} seconds.`;
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
		}
	}
</script>

<div class="stack">
	<h3>Quiet hours</h3>
	<p class="muted small">
		At night, only urgent problems get through. Everything else waits and arrives as one message when quiet hours end.
		Times are the server's clock{s ? ` (${s.timezone}, now ${s.now_local})` : ''}.
	</p>
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	{#if info}<div class="notice ok" role="status">{info}</div>{/if}
	{#if s}
		<div data-testid="quiet">
			<label class="check">
				<input
					type="checkbox"
					data-testid="quiet-enabled"
					checked={s.quiet.enabled}
					disabled={busy}
					onchange={(e) => change('/v1/notify/quiet-hours', { enabled: e.currentTarget.checked })}
				/>
				<span>Hold non-urgent messages during quiet hours</span>
			</label>
			<form
				class="row times"
				onsubmit={(e) => {
					e.preventDefault();
					change('/v1/notify/quiet-hours', { from, to }, 'Quiet hours saved.');
				}}
			>
				<label>
					From
					<input type="time" data-testid="quiet-from" bind:value={from} required />
				</label>
				<label>
					Until
					<input type="time" data-testid="quiet-to" bind:value={to} required />
				</label>
				<button class="small" type="submit" disabled={busy || (from === s.quiet.from && to === s.quiet.to)}>Save times</button>
			</form>
			<label class="check">
				<input
					type="checkbox"
					data-testid="quiet-silent"
					checked={s.quiet.silent_urgent}
					disabled={busy}
					onchange={(e) => change('/v1/notify/quiet-hours', { silent_urgent: e.currentTarget.checked })}
				/>
				<span>
					Also make urgent messages silent during quiet hours
					<span class="hint">They still arrive at once, just without a sound or vibration.</span>
				</span>
			</label>
			<div class="small" data-testid="quiet-status">
				{#if !s.quiet.enabled}
					<span class="badge">Off</span>
				{:else if s.quiet.active}
					<span class="badge ok">Quiet right now</span>
				{:else}
					<span class="badge">Not quiet right now</span>
				{/if}
				{#if s.quiet.held > 0}
					<span data-testid="quiet-held">{s.quiet.held} message{s.quiet.held === 1 ? '' : 's'} waiting.</span>
				{/if}
			</div>
			<div class="muted small">
				Urgent, always sent: {s.quiet.urgent_events.map((id) => labels[id] ?? id).join('; ')}.
			</div>
		</div>
	{/if}

	<h3>Weekly digest</h3>
	<p class="muted small">
		One message a week: updates waiting, disk space, the last backup of each app, a pending reboot and the week's
		failures. It is held for quiet hours like any other message.
	</p>
	{#if s}
		<div data-testid="digest">
			<label class="check">
				<input
					type="checkbox"
					data-testid="digest-enabled"
					checked={s.digest.enabled}
					disabled={busy}
					onchange={(e) => change('/v1/notify/digest', { enabled: e.currentTarget.checked })}
				/>
				<span>Send a weekly digest</span>
			</label>
			<form
				class="row times"
				onsubmit={(e) => {
					e.preventDefault();
					change('/v1/notify/digest', { day, time }, 'Digest time saved.');
				}}
			>
				<label>
					Day
					<select data-testid="digest-day" bind:value={day}>
						{#each DAYS as [id, name] (id)}<option value={id}>{name}</option>{/each}
					</select>
				</label>
				<label>
					At
					<input type="time" data-testid="digest-time" bind:value={time} required />
				</label>
				<button class="small" type="submit" disabled={busy || (day === s.digest.day && time === s.digest.time)}>Save</button>
				<button class="small" type="button" data-testid="digest-now" onclick={sendNow} disabled={busy}>Send one now</button>
			</form>
			<div class="small" data-testid="digest-status">
				{#if s.digest.enabled && s.digest.next_local}
					Next digest: <b>{s.digest.next_local}</b> (server time).
				{:else}
					<span class="badge">Off</span>
				{/if}
				{#if s.digest.last_sent_at}Last one {ago(s.digest.last_sent_at)}.{/if}
			</div>
		</div>
	{/if}
</div>

<style>
	h3 {
		margin-top: 0.4rem;
	}
	.check {
		display: flex;
		gap: 0.6rem;
		align-items: flex-start;
		font-weight: 400;
		margin-bottom: 0.5rem;
	}
	.hint {
		display: block;
	}
	.times {
		align-items: flex-end;
		margin-bottom: 0.6rem;
	}
</style>
