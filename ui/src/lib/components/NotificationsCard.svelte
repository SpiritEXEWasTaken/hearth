<script lang="ts">
	import { onMount } from 'svelte';
	import { get, put, del, post, errorText } from '#lib/api.ts';
	import { ago } from '#lib/format.ts';
	import Modal from '#lib/components/Modal.svelte';

	type Telegram = {
		configured: boolean;
		bot_username: string | null;
		chat_id: string | null;
		last_ok_at: number | null;
		last_error: string | null;
		last_error_at: number | null;
	};
	type Chat = { id: string; name: string };

	let t = $state<Telegram | null>(null);
	let token = $state('');
	let chatId = $state('');
	let error = $state('');
	let info = $state('');
	let busy = $state(false);
	let chats = $state<Chat[]>([]);
	let searched = $state(false);
	let removeOpen = $state(false);

	async function load() {
		try {
			t = (await get<{ telegram: Telegram }>('/v1/notify')).telegram;
			chatId = t.chat_id ?? '';
		} catch (e) {
			error = errorText(e);
		}
	}
	onMount(load);

	async function run(what: () => Promise<void>) {
		error = '';
		info = '';
		busy = true;
		try {
			await what();
		} catch (e) {
			error = errorText(e);
		} finally {
			busy = false;
			await load();
		}
	}

	function saveToken(e: SubmitEvent) {
		e.preventDefault();
		const tk = token;
		return run(async () => {
			await put('/v1/notify/telegram', { token: tk });
			token = '';
			chats = [];
			searched = false;
			info = 'Bot saved. Now open your bot in Telegram, press Start, and use "Find my chat".';
		});
	}

	function saveChat(e: SubmitEvent) {
		e.preventDefault();
		return run(async () => {
			await put('/v1/notify/telegram', { chat_id: chatId });
			info = 'Chat saved.';
		});
	}

	function findChat() {
		return run(async () => {
			const r = await post<{ chats: Chat[] }>('/v1/notify/telegram/find-chat', {});
			chats = r.chats;
			searched = true;
			if (chats.length === 1) {
				chatId = chats[0].id;
				await put('/v1/notify/telegram', { chat_id: chatId });
				info = `Found ${chats[0].name}. Chat saved.`;
			}
		});
	}

	function pick(c: Chat) {
		return run(async () => {
			await put('/v1/notify/telegram', { chat_id: c.id });
			chats = [];
			info = `Chat saved (${c.name}).`;
		});
	}

	function sendTest() {
		return run(async () => {
			await post('/v1/notify/test', {});
			info = 'Test message sent. Check Telegram.';
		});
	}

	async function remove() {
		removeOpen = false;
		await run(async () => {
			await del('/v1/notify/telegram');
			chats = [];
			searched = false;
		});
	}
</script>

<div class="stack">
	<h3>Telegram</h3>
	<p class="muted small">
		Hearth can message you on Telegram. Create your own bot: in Telegram open <span class="mono">@BotFather</span>, send
		<span class="mono">/newbot</span>, and copy the token it gives you. Then open your new bot, press <b>Start</b> (or send
		<span class="mono">/start</span>), and come back here. The token is stored only on this server and never shown again.
	</p>
	{#if error}<div class="notice bad" role="alert">{error}</div>{/if}
	{#if info}<div class="notice ok" role="status">{info}</div>{/if}

	{#if t?.configured}
		<div>
			<span class="badge ok">Bot</span> <span class="mono">@{t.bot_username ?? 'bot'}</span>
			{#if t.chat_id}· chat <span class="mono">{t.chat_id}</span>{/if}
		</div>
		{#if t.last_error}
			<div class="notice bad">
				Last message failed{t.last_error_at ? ` ${ago(t.last_error_at)}` : ''}: {t.last_error}
			</div>
		{/if}
		{#if t.last_ok_at}
			<div class="muted small">Last message sent {ago(t.last_ok_at)}.</div>
		{:else}
			<div class="muted small">No message sent yet.</div>
		{/if}

		<div class="row">
			<button class="small" onclick={findChat} disabled={busy}>Find my chat</button>
			<button class="small primary" onclick={sendTest} disabled={busy || !t.chat_id}>Send a test</button>
			<button class="small danger" onclick={() => (removeOpen = true)} disabled={busy}>Remove</button>
		</div>
		{#if searched && chats.length === 0}
			<div class="notice">
				No private chat found. Open your bot in Telegram, press Start, then try again. (Group chats aren't offered.)
			</div>
		{/if}
		{#if chats.length > 1}
			<div class="stack">
				<div class="small">More than one chat wrote to the bot. Which one is yours?</div>
				{#each chats as c (c.id)}
					<button class="small" onclick={() => pick(c)}>{c.name} <span class="mono">({c.id})</span></button>
				{/each}
			</div>
		{/if}
		<form class="row" onsubmit={saveChat}>
			<label>
				Chat ID
				<input bind:value={chatId} inputmode="numeric" autocomplete="off" placeholder="found automatically" />
			</label>
			<button class="small" type="submit" disabled={busy || !chatId}>Save chat</button>
		</form>
		<details>
			<summary class="small">Use a different bot</summary>
			<form class="stack" onsubmit={saveToken}>
				<label>
					New bot token
					<input type="password" bind:value={token} autocomplete="off" required />
				</label>
				<button class="small" type="submit" disabled={busy}>Save bot</button>
			</form>
		</details>
	{:else}
		<form class="stack" onsubmit={saveToken}>
			<label>
				Bot token
				<span class="hint">From @BotFather, like 123456789:AA… Hidden once saved.</span>
				<input type="password" bind:value={token} autocomplete="off" required />
			</label>
			<div class="row"><button class="primary" type="submit" disabled={busy}>Save bot</button></div>
		</form>
	{/if}
</div>

<Modal title="Remove the Telegram channel?" bind:open={removeOpen}>
	<p>Hearth forgets the bot token and the chat. Nothing is deleted in Telegram.</p>
	{#snippet actions()}
		<button onclick={() => (removeOpen = false)}>Cancel</button>
		<button class="danger solid" onclick={remove}>Remove</button>
	{/snippet}
</Modal>

<style>
	h3 {
		margin-top: 0.4rem;
	}
</style>
