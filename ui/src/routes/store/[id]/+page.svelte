<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { get, post, errorText } from '#lib/api.ts';
	import type { StoreEntryView, InstallPlan, HostFacts, StoreOption, Library } from '#lib/types.ts';
	import { badges, sizeText } from '#lib/store.ts';
	import { session } from '#lib/session.svelte.ts';
	import { JobRun } from '#lib/components/jobrun.svelte.ts';
	import Icon from '#lib/components/Icon.svelte';
	import Modal from '#lib/components/Modal.svelte';
	import JobPanel from '#lib/components/JobPanel.svelte';
	import FolderPicker from '#lib/components/FolderPicker.svelte';

	const id = $derived(page.params.id ?? '');
	let view = $state<StoreEntryView | null>(null);
	let host = $state<HostFacts | null>(null);
	let error = $state('');
	let plan = $state<InstallPlan | null>(null);
	let planning = $state(false);
	let planError = $state('');

	// The install form.
	let name = $state('');
	let answers = $state<Record<string, string>>({});
	let ports = $state<Record<string, number>>({});
	let https = $state(false);
	// A program entry (no Docker): the Linux user it goes to, and whether its optional service runs.
	let user = $state('');
	let service = $state(false);
	const native = $derived(plan?.kind === 'native');
	// Chosen add-ons (store ids), and the app this is being added to (?parent=).
	let addons = $state<string[]>([]);
	const parent = $derived(page.url.searchParams.get('parent') ?? undefined);
	let showCompose = $state(false);
	// Guided setup. `libraries` and `models` stay null (Hearth's suggestion) until one is changed.
	let username = $state('');
	let password = $state('');
	let libraries = $state<Library[] | null>(null);
	let models = $state<string[] | null>(null);
	const job = new JobRun();

	function setupAnswers() {
		return {
			username: username || undefined,
			password: password || undefined,
			libraries: libraries ?? undefined,
			models: models ?? undefined
		};
	}

	const goodAtNames: Record<string, string> = {
		chat: 'Chat',
		writing: 'Writing',
		reasoning: 'Reasoning',
		coding: 'Coding',
		vision: 'Looking at images',
		small: 'Small and fast'
	};
	const fitNames: Record<string, string> = { fits: 'Fits', tight: 'Tight', too_big: 'Too big' };
	const fitTones: Record<string, string> = { fits: 'ok', tight: 'warn', too_big: 'bad' };

	function toggleModel(id: string, on: boolean) {
		const current = models ?? plan?.setup?.selected_models ?? [];
		models = on ? [...current.filter((x) => x !== id), id] : current.filter((x) => x !== id);
		replan();
	}

	const libraryNames: Record<string, string> = {
		movies: 'Movies',
		tvshows: 'Shows',
		music: 'Music',
		homevideos: 'Home videos and photos',
		books: 'Books'
	};

	function setLibrary(folder: string, type: string) {
		const rest = (libraries ?? plan?.setup?.libraries ?? []).filter((l) => l.folder !== folder);
		libraries = type ? [...rest, { folder, type }] : rest;
		replan();
	}

	async function load() {
		try {
			const [v, list] = await Promise.all([
				get<StoreEntryView>(`/v1/store/apps/${encodeURIComponent(id)}`),
				get<{ host: HostFacts }>('/v1/store')
			]);
			view = v;
			host = list.host;
			plan = v.plan;
			name = v.plan.name;
			answers = { ...v.plan.answers };
			ports = Object.fromEntries(v.plan.ports.filter((p) => p.env).map((p) => [p.env as string, p.port]));
			https = v.plan.https;
			user = v.plan.user ?? '';
			service = v.plan.service?.default ?? false;
			addons = v.plan.addons.filter((a) => a.selected).map((a) => a.entry);
			username = v.plan.setup?.account?.username ?? '';
			// From an "Add to Hearth" link: preselect add-ons and options that exist (nothing installs yet).
			const q = page.url.searchParams;
			const want = (q.get('addons') ?? '').split(',');
			const linked = v.plan.addons.filter((a) => want.includes(a.entry)).map((a) => a.entry);
			if (linked.length) addons = [...new Set([...addons, ...linked])];
			let fromLink = linked.length > 0;
			for (const o of v.plan.options) {
				const c = q.get(`opt.${o.id}`);
				if (c !== null && c !== answers[o.id] && !o.unavailable[c]) {
					answers[o.id] = c;
					fromLink = true;
				}
			}
			if (parent || fromLink) replan();
			error = '';
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	let timer: ReturnType<typeof setTimeout> | undefined;
	let seq = 0;
	function replan() {
		clearTimeout(timer);
		timer = setTimeout(async () => {
			const mine = ++seq;
			planning = true;
			try {
				const p = await post<InstallPlan>(`/v1/store/apps/${encodeURIComponent(id)}/plan`, {
					name,
					options: answers,
					ports,
					https,
					addons,
					parent,
					user: user || undefined,
					service,
					setup: setupAnswers()
				});
				if (mine === seq) {
					plan = p;
					if (p.kind === 'native' && p.user && !user) user = p.user;
					planError = '';
				}
			} catch (e) {
				if (mine === seq) planError = errorText(e);
			} finally {
				if (mine === seq) planning = false;
			}
		}, 300);
	}

	function unavailable(o: StoreOption, choice: string): string | undefined {
		return plan?.options.find((x) => x.id === o.id)?.unavailable[choice];
	}

	async function install() {
		if (!plan || !view) return;
		const done = await job.run(`Installing ${view.entry.name}`, () =>
			post<{ job: string }>(`/v1/store/apps/${encodeURIComponent(id)}/install`, {
				name: plan!.name,
				options: answers,
				ports: Object.fromEntries(plan!.ports.filter((p) => p.env).map((p) => [p.env as string, p.port])),
				https,
				addons,
				parent,
				user: user || undefined,
				service,
				setup: setupAnswers()
			})
		);
		if (done?.status === 'succeeded') {
			job.open = false;
			await goto(`/apps/${encodeURIComponent(plan.name)}?installed=1`);
		}
	}

	const checkIcon = { ok: 'check', info: 'info', warn: 'alert', error: 'alert' } as const;
	const errors = $derived(plan?.checks.filter((c) => c.level === 'error').length ?? 0);
</script>

<svelte:head><title>{view?.entry.name ?? 'Store'} · Hearth</title></svelte:head>

<a class="back muted small" href="/store"><Icon name="back" size={16} /> Store</a>

{#if error && !view}
	<div class="notice bad">{error}</div>
{:else if !view}
	<div class="card muted">Loading…</div>
{:else}
	{@const e = view.entry}
	<header class="head">
		<img src={`/v1/store/icons/${encodeURIComponent(e.id)}`} alt="" width="72" height="72" />
		<div class="title">
			<h1>{e.name}</h1>
			<p class="muted">{e.summary}</p>
			<div class="badges">
				{#each badges(view.app.badges, host ?? undefined) as b (b.kind)}
					<span class="badge {b.tone ?? ''}" title={b.title}>{b.text}</span>
				{/each}
			</div>
		</div>
	</header>

	{#if parent}
		<div class="notice">Installing as an add-on of <a href={`/apps/${encodeURIComponent(parent)}`}>{parent}</a>.</div>
	{/if}
	{#if view.installed.length}
		<div class="notice ok">
			Installed here as
			{#each view.installed as n, i (n)}{i ? ', ' : ''}<a href={`/apps/${encodeURIComponent(n)}`}>{n}</a>{/each}.
		</div>
	{/if}
	{#if e.notice}
		<div class="notice warn" data-testid="content-notice"><Icon name="info" size={16} /> {e.notice}</div>
	{/if}

	{#if e.screenshots?.length}
		<div class="shots" aria-label="Screenshots">
			{#each e.screenshots ?? [] as s (s.file)}
				<figure>
					<img src={`/v1/store/files/${encodeURIComponent(e.id)}/${s.file}`} alt={s.caption} loading="lazy" />
					<figcaption class="muted small">{s.caption}</figcaption>
				</figure>
			{/each}
		</div>
	{/if}

	<div class="cols">
		<section class="stack">
			<div class="card stack">
				{#each e.description.split(/\n\s*\n/) as p, i (i)}
					<p>{p}</p>
				{/each}
			</div>
			<div class="card">
				<h2>Details</h2>
				<dl>
					<dt>Website</dt>
					<dd><a href={e.upstream.website} target="_blank" rel="noopener noreferrer">{e.upstream.website}</a></dd>
					<dt>Source code</dt>
					<dd><a href={e.upstream.source} target="_blank" rel="noopener noreferrer">{e.upstream.source}</a></dd>
					{#if e.upstream.docs}
						<dt>Docs</dt>
						<dd><a href={e.upstream.docs} target="_blank" rel="noopener noreferrer">{e.upstream.docs}</a></dd>
					{/if}
					<dt>Licence</dt>
					<dd>{e.license}</dd>
					<dt>Store id</dt>
					<dd class="mono small">{e.id}</dd>
				</dl>
			</div>
		</section>

		<section class="card stack install" aria-label="Install">
			<h2>Install</h2>
			{#if !session.isAdmin}
				<p class="muted small">Only admins can install apps. Here's how it would fit this server:</p>
			{/if}
			<label>
				Name on this server
				<input bind:value={name} oninput={replan} disabled={!session.isAdmin} autocomplete="off" />
			</label>

			{#if native}
				<div class="notice" data-testid="native-notice">
					<Icon name="info" size={16} />
					<span>
						Installs a program on this server for one Linux user, not a Docker app. It has no containers,
						ports or web address of its own.
					</span>
				</div>

				<label>
					Install it for
					<select
						aria-label="Linux user"
						value={user || plan?.user || ''}
						disabled={!session.isAdmin}
						onchange={(ev) => {
							user = (ev.currentTarget as HTMLSelectElement).value;
							replan();
						}}
					>
						{#each plan?.users ?? [] as u (u)}
							<option value={u}>{u}</option>
						{/each}
					</select>
					<span class="hint">
						The program goes into this user's home folder and runs with that user's rights. Hearth can't
						install a program for root.
					</span>
				</label>

				{#if plan?.integrity}
					<p class="small"><strong>Checked download:</strong> {plan.integrity}</p>
				{/if}

				{#if plan?.steps?.length}
					<fieldset data-testid="native-steps">
						<legend>What the install does</legend>
						{#each plan.steps ?? [] as st, i (i)}
							<div class="step"><span class="muted small mono">{i + 1}</span><span>{st}</span></div>
						{/each}
					</fieldset>
				{/if}

				{#if plan?.service}
					<label class="check">
						<input
							type="checkbox"
							data-testid="native-service"
							checked={service}
							disabled={!session.isAdmin}
							onchange={(ev) => {
								service = (ev.currentTarget as HTMLInputElement).checked;
								replan();
							}}
						/>
						<span>
							{plan.service.title}
							<span class="hint">{plan.service.description}</span>
						</span>
					</label>
				{/if}

				{#if plan?.remove?.length}
					<p class="hint">
						Uninstall removes only <span class="mono">{plan.remove.join(', ')}</span>. The user's settings and
						other files stay.
					</p>
				{/if}
			{/if}

			{#if plan?.kind === 'package'}
				<div class="notice" data-testid="package-notice">
					<Icon name="info" size={16} />
					<span>
						Installs a system package with apt, for the whole server (it needs root), not a Docker app. It has
						no containers, ports or web address.
					</span>
				</div>
				{#if plan?.integrity}
					<p class="small"><strong>Checked package:</strong> {plan.integrity}</p>
				{/if}
				{#if plan?.steps?.length}
					<fieldset data-testid="package-steps">
						<legend>What the install does</legend>
						{#each plan?.steps ?? [] as st, i (i)}
							<div class="step"><span class="muted small mono">{i + 1}</span><span>{st}</span></div>
						{/each}
					</fieldset>
				{/if}
				{#if plan?.remove?.length}
					<p class="hint">Uninstall: {(plan?.remove ?? []).join(' ')}</p>
				{/if}
			{/if}

			{#each e.options ?? [] as o (o.id)}
				{#if o.kind === 'switch'}
					<label class="check">
						<input
							type="checkbox"
							checked={answers[o.id] === 'true'}
							disabled={!session.isAdmin}
							onchange={(ev) => {
								answers[o.id] = (ev.currentTarget as HTMLInputElement).checked ? 'true' : 'false';
								replan();
							}}
						/>
						<span>
							{o.label}
							{#if o.help}<span class="hint">{o.help}</span>{/if}
						</span>
					</label>
				{:else if o.kind === 'choice' || o.kind === 'gpu'}
					<fieldset>
						<legend>{o.label}</legend>
						{#if o.help}<p class="hint">{o.help}</p>{/if}
						{#each o.choices ?? [] as c (c.id)}
							{@const why = unavailable(o, c.id)}
							<label class="check" class:dim={why}>
								<input
									type="radio"
									name={`opt-${o.id}`}
									value={c.id}
									checked={answers[o.id] === c.id}
									disabled={!session.isAdmin || !!why}
									onchange={() => {
										answers[o.id] = c.id;
										replan();
									}}
								/>
								<span>{c.label}{#if why}<span class="hint">Not on this server: {why}</span>{/if}</span>
							</label>
						{/each}
					</fieldset>
				{:else}
					<label>
						{o.label}
						{#if o.help}<span class="hint">{o.help}</span>{/if}
						{#if o.kind === 'folder' && session.isAdmin}
							<FolderPicker
								value={answers[o.id] ?? ''}
								onpick={(p) => {
									answers[o.id] = p;
									libraries = null;
									replan();
								}}
							/>
						{/if}
						<input
							value={(answers[o.id] ?? '').replace('${APP_DATA}', plan?.data_dir ?? '')}
							disabled={!session.isAdmin}
							oninput={(ev) => {
								const v = (ev.currentTarget as HTMLInputElement).value;
								const dd = plan?.data_dir ?? '';
								answers[o.id] = dd && v.startsWith(dd) ? '${APP_DATA}' + v.slice(dd.length) : v;
								libraries = null;
								replan();
							}}
						/>
					</label>
				{/if}
			{/each}

			{#if plan?.setup?.account}
				<fieldset data-testid="setup-account">
					<legend>Your account</legend>
					<label>
						Username
						<input bind:value={username} oninput={replan} disabled={!session.isAdmin} autocomplete="off" />
					</label>
					<label>
						Password
						<span class="hint">
							At least {plan.setup.account.min_password} characters. Leave empty and Hearth makes one up; you
							can see it on the app's page.
						</span>
						<input
							type="password"
							bind:value={password}
							oninput={replan}
							disabled={!session.isAdmin}
							autocomplete="new-password"
						/>
					</label>
				</fieldset>
			{/if}

			{#if plan?.setup?.library_types.length}
				<fieldset data-testid="setup-libraries">
					<legend>Libraries</legend>
					{#each plan.setup.folders as folder (folder)}
						<label class="port">
							<span>{folder}</span>
							<select
								aria-label={`Library type of ${folder}`}
								value={plan.setup.libraries.find((l) => l.folder === folder)?.type ?? ''}
								disabled={!session.isAdmin}
								onchange={(ev) => setLibrary(folder, (ev.currentTarget as HTMLSelectElement).value)}
							>
								<option value="">No library</option>
								{#each plan.setup.library_types as t (t)}
									<option value={t}>{libraryNames[t] ?? t}</option>
								{/each}
							</select>
						</label>
					{:else}
						<p class="hint">
							Pick a media folder with subfolders such as Movies, Shows or Music and Hearth makes the libraries.
							You can also add them later in the app.
						</p>
					{/each}
				</fieldset>
			{/if}

			{#if plan?.setup && (plan.setup.steps.length || plan.setup.checklist.length)}
				<div class="small" data-testid="setup-steps">
					{#if plan.setup.steps.length}
						<p>After it starts, Hearth does this for you: {plan.setup.steps.join(', ').toLowerCase()}.</p>
					{/if}
					{#if plan.setup.checklist.length}
						<p>Left for you to do:</p>
						<ul>
							{#each plan.setup.checklist as line, i (i)}<li>{line}</li>{/each}
						</ul>
					{/if}
				</div>
			{/if}

			{#if plan?.setup?.models.length}
				<fieldset data-testid="setup-models">
					<legend>Models to download</legend>
					<p class="hint">
						Pick at least one. Once Ollama starts, Hearth downloads the models you tick. Each one is an open AI
						model; "Tight" means it runs but other apps may have to make room, and "Too big" models aren't offered
						for this server.
					</p>
					{#each plan.setup.models as m (m.id)}
						<label class="model" data-testid="model-{m.id}">
							<span class="model-head">
								<input
									type="checkbox"
									checked={m.selected}
									disabled={!session.isAdmin || m.fit === 'too_big'}
									onchange={(ev) => toggleModel(m.id, (ev.currentTarget as HTMLInputElement).checked)}
								/>
								<strong>{m.title}</strong>
								<span class="muted small">{m.id}</span>
								{#if m.recommended}<span class="badge accent">Recommended</span>{/if}
								<span class="badge {fitTones[m.fit]}">{fitNames[m.fit]}</span>
							</span>
							<span class="hint">
								{m.good_at.map((g) => goodAtNames[g] ?? g).join(', ')}. Download {sizeText(m.download_mb)}, needs
								about {sizeText(m.ram_mb)} of memory.{#if m.note} {m.note}{/if}
							</span>
						</label>
					{/each}
				</fieldset>
			{/if}

			{#if plan && plan.ports.some((p) => p.env && p.movable)}
				<fieldset>
					<legend>Ports</legend>
					{#each plan.ports.filter((p, i, all) => p.env && p.movable && all.findIndex((q) => q.env === p.env) === i) as p (p.env)}
						<label class="port">
							<span>{p.label}</span>
							<input
								type="number"
								min="1024"
								max="65535"
								value={ports[p.env as string] ?? p.port}
								disabled={!session.isAdmin}
								oninput={(ev) => {
									const n = Number((ev.currentTarget as HTMLInputElement).value);
									if (n > 0) ports[p.env as string] = n;
									replan();
								}}
							/>
						</label>
					{/each}
				</fieldset>
			{/if}

			{#if e.web && e.web.https !== 'no'}
				<label class="check">
					<input type="checkbox" bind:checked={https} onchange={replan} disabled={!session.isAdmin} />
					<span>
						Turn on HTTPS for this app
						<span class="hint">
							{e.web.https === 'required'
								? 'Needed: the app and its phone apps only work over HTTPS.'
								: 'Recommended for phone apps and camera access. You can also do it later.'}
						</span>
					</span>
				</label>
			{/if}

			{#if !parent && plan?.addons.length}
				<fieldset data-testid="addons">
					<legend>Add-ons</legend>
					{#each plan.addons as a (a.entry)}
						<label class="check">
							<input
								type="checkbox"
								checked={addons.includes(a.entry)}
								disabled={!session.isAdmin}
								onchange={(ev) => {
									addons = (ev.currentTarget as HTMLInputElement).checked
										? [...addons, a.entry]
										: addons.filter((x) => x !== a.entry);
									replan();
								}}
							/>
							<span>
								{a.name}
								<span class="hint">{a.reason}</span>
								{#if a.provided_by}
									<span class="hint">Already provided by “{a.provided_by}” (built in). Tick only for a second one.</span>
								{/if}
								{#if a.existing}
									<span class="hint">Already running as “{a.existing}”: it gets linked, not installed again.</span>
								{/if}
							</span>
						</label>
					{/each}
				</fieldset>
			{/if}

			<div class="checks" aria-live="polite" data-testid="host-checks">
				<h3>
					Checks for this server
					{#if planning}<span class="muted small">checking…</span>{/if}
				</h3>
				{#if planError}<div class="notice bad">{planError}</div>{/if}
				{#each plan?.checks ?? [] as c, i (i)}
					<div class="chk {c.level}">
						<Icon name={checkIcon[c.level]} size={16} />
						<span>{c.message}</span>
					</div>
				{/each}
			</div>

			{#if session.isAdmin}
				<button
					class="primary"
					onclick={install}
					disabled={!plan || !plan.ok || planning || job.active}
					data-testid="install-button"
				>
					<Icon name="download" size={18} />
					{errors ? `Can't install (${errors} problem${errors > 1 ? 's' : ''})` : `Install ${e.name}`}
				</button>
				{#if plan && native}
					<p class="muted small">
						Installs for <strong>{plan.user}</strong>, in that user's home folder. Hearth writes nothing outside it
						except its own record of the app.
					</p>
				{:else if plan}
					<p class="muted small">
						Downloads about {sizeText(plan.download_mb)}. Data goes to <span class="mono">{plan.data_dir}</span>.
					</p>
					<button class="ghost small" onclick={() => (showCompose = !showCompose)}>
						{showCompose ? 'Hide' : 'Show'} the setup file (advanced)
					</button>
					{#if showCompose}<pre class="log">{plan.compose}</pre>{/if}
				{/if}
			{/if}
		</section>
	</div>
{/if}

<Modal title={job.title || 'Installing'} bind:open={job.open} wide>
	<JobPanel title="" lines={job.lines} job={job.job} error={job.error} />
	{#snippet actions()}
		<button class="primary" onclick={() => (job.open = false)} disabled={job.active}>{job.active ? 'Working…' : 'Close'}</button>
	{/snippet}
</Modal>

<style>
	.back {
		display: inline-flex;
		align-items: center;
		gap: 0.2rem;
		text-decoration: none;
		margin-bottom: 0.8rem;
	}
	.head {
		display: flex;
		gap: 1rem;
		align-items: center;
		margin-bottom: 1rem;
	}
	.head img {
		object-fit: contain;
		border-radius: 22%;
		flex: none;
	}
	.title {
		display: flex;
		flex-direction: column;
		gap: 0.35rem;
		min-width: 0;
	}
	.title p {
		margin: 0;
	}
	.badges {
		display: flex;
		gap: 0.3rem;
		flex-wrap: wrap;
	}
	.notice {
		margin-bottom: 1rem;
	}
	.shots {
		display: flex;
		gap: 0.85rem;
		overflow-x: auto;
		scroll-snap-type: x mandatory;
		padding-bottom: 0.5rem;
		margin-bottom: 1rem;
	}
	.shots figure {
		margin: 0;
		flex: 0 0 min(88%, 620px);
		scroll-snap-align: start;
	}
	.shots img {
		width: 100%;
		border-radius: var(--radius-sm);
		border: 1px solid var(--border);
		display: block;
	}
	.cols {
		display: grid;
		grid-template-columns: minmax(0, 1fr) minmax(300px, 400px);
		gap: 1rem;
		align-items: start;
	}
	@media (max-width: 860px) {
		.cols {
			grid-template-columns: 1fr;
		}
	}
	.card p {
		margin: 0;
	}
	dl {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: 0.35rem 1rem;
		margin: 0.5rem 0 0;
		overflow-wrap: anywhere;
	}
	dt {
		color: var(--text-muted);
	}
	dd {
		margin: 0;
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
	.hint {
		display: block;
		font-weight: 400;
		color: var(--text-muted);
		font-size: 0.8rem;
		margin: 0;
	}
	label.check {
		display: flex;
		flex-direction: row;
		gap: 0.55rem;
		align-items: flex-start;
		font-weight: 500;
	}
	label.check input {
		width: auto;
		margin-top: 0.2rem;
		flex: none;
	}
	label.dim {
		opacity: 0.55;
	}
	label.port {
		display: flex;
		flex-direction: row;
		align-items: center;
		gap: 0.6rem;
		justify-content: space-between;
		font-weight: 500;
	}
	label.port input {
		width: 7rem;
	}
	.checks h3 {
		font-size: 0.95rem;
		margin: 0.3rem 0 0.4rem;
		display: flex;
		gap: 0.5rem;
		align-items: baseline;
	}
	.chk {
		display: flex;
		gap: 0.45rem;
		align-items: flex-start;
		font-size: 0.88rem;
		padding: 0.2rem 0;
	}
	.chk :global(svg) {
		flex: none;
		margin-top: 0.15rem;
	}
	.chk.ok :global(svg) {
		color: var(--ok);
	}
	.chk.info :global(svg) {
		color: var(--info);
	}
	.chk.warn :global(svg) {
		color: var(--warn);
	}
	.chk.error {
		color: var(--bad);
	}
	.log {
		max-height: 320px;
		font-size: 0.78rem;
	}
	.model {
		font-weight: 400;
		padding: 0.4rem 0;
		border-top: 1px solid var(--border, #0001);
	}
	.model-head {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 0.4rem;
	}
	.model-head input {
		margin: 0;
	}
	.step {
		display: flex;
		gap: 0.5rem;
		align-items: baseline;
		font-size: 0.9rem;
	}
	.step span:first-child {
		flex: none;
		min-width: 1rem;
		text-align: right;
	}
	.notice :global(svg) {
		flex: none;
	}
</style>
