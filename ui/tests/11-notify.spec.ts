import { test, expect } from '@playwright/test';
import { login, apiAs } from './helpers';

// Telegram notifications (batch 1: channel, find my chat, send a test). The daemon talks to a
// FAKE Telegram server (ci/fake-telegram.py, HEARTH_TELEGRAM_API), never the real one.
const FAKE = 'http://127.0.0.1:18766';
const TOKEN = '123456789:AAH-e2e-fake-token-0123456789abcdefgh';
const SECRET_PART = 'AAH-e2e-fake-token-0123456789abcdefgh';
test.describe.configure({ mode: 'serial' });

const control = (body: unknown) =>
	fetch(`${FAKE}/__control`, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } });
const fakeState = async () => (await fetch(`${FAKE}/__sent`)).json() as Promise<{ sent: any[]; seen: any[] }>;

test.beforeAll(async () => {
	await fetch(`${FAKE}/__reset`, { method: 'POST', body: '{}' });
	// Remove anything a previous run left behind.
});

test('a wrong token is refused and nothing is saved', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	await page.getByLabel('Bot token').fill('nonsense');
	await page.getByRole('button', { name: 'Save bot' }).click();
	await expect(page.getByRole('alert')).toContainText("doesn't look like a bot token");
	// A well-formed token that Telegram rejects.
	await page.getByLabel('Bot token').fill('123456789:AAH-wrong-token-0123456789abcdefghijk');
	await page.getByRole('button', { name: 'Save bot' }).click();
	await expect(page.getByRole('alert')).toContainText('rejected the bot token');
	const st = await apiAs(page, 'GET', '/v1/notify');
	expect(st.data.telegram.configured).toBe(false);
	// The rejected token isn't echoed anywhere.
	expect(JSON.stringify(st)).not.toContain('wrong-token');
	await expect(page.locator('body')).not.toContainText('wrong-token');
});

test('saving the bot shows its name, never the token', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	await page.getByLabel('Bot token').fill(TOKEN);
	await page.getByRole('button', { name: 'Save bot' }).click();
	await expect(page.getByText('@hearth_e2e_bot')).toBeVisible();
	await expect(page.locator('body')).not.toContainText(SECRET_PART);
	const st = await apiAs(page, 'GET', '/v1/notify');
	expect(JSON.stringify(st)).not.toContain(SECRET_PART);
	expect(st.data.telegram.chat_id).toBeNull();
	// "Send a test" waits for a chat.
	await expect(page.getByRole('button', { name: 'Send a test' })).toBeDisabled();
});

test('find my chat offers private chats only and fills the chat ID', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	// Nobody wrote to the bot yet.
	await page.getByRole('button', { name: 'Find my chat' }).click();
	await expect(page.getByText('No private chat found')).toBeVisible();
	// A group and one person write to the bot: only the person is found.
	await control({
		updates: [
			{ update_id: 1, message: { chat: { id: -1001, type: 'group', title: 'Family' }, text: '/start' } },
			{ update_id: 2, message: { chat: { id: 4242, type: 'private', first_name: 'Sam' }, text: '/start' } }
		]
	});
	await page.getByRole('button', { name: 'Find my chat' }).click();
	await expect(page.getByRole('status')).toContainText('Found Sam');
	await expect(page.getByLabel('Chat ID')).toHaveValue('4242');
	const st = await apiAs(page, 'GET', '/v1/notify');
	expect(st.data.telegram.chat_id).toBe('4242');
});

test('send a test delivers a bold-titled HTML message without secrets', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	await page.getByRole('button', { name: 'Send a test' }).click();
	await expect(page.getByRole('status')).toContainText('Test message sent');
	await expect(page.getByText(/Last message sent/)).toBeVisible();
	const { sent } = await fakeState();
	expect(sent).toHaveLength(1);
	expect(sent[0].chat_id).toBe('4242');
	expect(sent[0].parse_mode).toBe('HTML');
	expect(sent[0].text).toMatch(/^ℹ️ <b>Hearth test from .+<\/b>\n/);
	expect(sent[0].text.length).toBeLessThanOrEqual(4096);
	expect(sent[0].text).not.toContain(SECRET_PART);
});

test('a broken Telegram shows the error and recovers', async ({ page }) => {
	await login(page);
	await control({ send_status: 500 });
	await page.goto('/settings#notifications');
	await page.getByRole('button', { name: 'Send a test' }).click();
	await expect(page.getByRole('alert').first()).toContainText('fake failure');
	await expect(page.getByText(/Last message failed/)).toBeVisible();
	// The daemon is fine and still answers.
	expect((await apiAs(page, 'GET', '/v1/notify')).ok).toBe(true);
	await control({ send_status: null });
	await page.getByRole('button', { name: 'Send a test' }).click();
	await expect(page.getByRole('status')).toContainText('Test message sent');
	await expect(page.getByText(/Last message failed/)).toHaveCount(0);
});

test('the token never reaches the API, only the fake server', async ({ page }) => {
	await login(page);
	for (const path of ['/v1/notify']) {
		const res = await page.request.get(path);
		expect(await res.text()).not.toContain(SECRET_PART);
	}
	const { seen } = await fakeState();
	expect(seen.every((s) => s.token === TOKEN || s.token.startsWith('123456789:AAH-wrong'))).toBe(true);
});

test('removing the channel forgets everything', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	await page.locator('#notifications').getByRole('button', { name: 'Remove', exact: true }).click();
	await page.getByRole('dialog').getByRole('button', { name: 'Remove' }).click();
	await expect(page.getByLabel('Bot token')).toBeVisible();
	const st = await apiAs(page, 'GET', '/v1/notify');
	expect(st.data.telegram.configured).toBe(false);
});
