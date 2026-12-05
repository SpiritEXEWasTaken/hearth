import { test, expect } from '@playwright/test';
import { login, apiAs, waitJob } from './helpers';

// Notification events (batch 2): switches, batching, the real "update applied" path.
// Talks to the FAKE Telegram server (ci/fake-telegram.py); the daemon runs with
// HEARTH_NOTIFY_FLUSH_SECS=2 so queued messages go out quickly.
const FAKE = 'http://127.0.0.1:18766';
const TOKEN = '123456789:AAH-e2e-fake-token-0123456789abcdefgh';
test.describe.configure({ mode: 'serial' });

const sent = async () => ((await (await fetch(`${FAKE}/__sent`)).json()) as { sent: any[] }).sent;
const reset = () => fetch(`${FAKE}/__reset`, { method: 'POST', body: '{}' });
const control = (body: unknown) =>
	fetch(`${FAKE}/__control`, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } });
const quiet = (ms = 4000) => new Promise((r) => setTimeout(r, ms));

test('set up a channel for the event tests', async ({ page }) => {
	await login(page);
	await reset();
	await control({ updates: [{ update_id: 1, message: { chat: { id: 4242, type: 'private', first_name: 'Sam' }, text: '/start' } }] });
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { token: TOKEN })).ok).toBe(true);
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { chat_id: '4242' })).ok).toBe(true);
});

test('all events are listed, on by default, and a switch sticks', async ({ page }) => {
	await login(page);
	await page.goto('/settings#notifications');
	const row = (id: string) => page.locator(`[data-event="${id}"]`);
	for (const id of ['updates_available', 'update_applied', 'update_failed', 'app_unhealthy', 'disk_full', 'backup_failed', 'reboot_pending', 'cert_expiring']) {
		await expect(row(id).getByRole('checkbox')).toBeChecked();
	}
	await row('disk_full').getByRole('checkbox').uncheck();
	await expect.poll(async () => (await apiAs(page, 'GET', '/v1/notify/events')).data.find((e: any) => e.id === 'disk_full').enabled).toBe(false);
	await page.reload();
	await expect(row('disk_full').getByRole('checkbox')).not.toBeChecked();
	await row('disk_full').getByRole('checkbox').check();
	await expect(row('disk_full').getByRole('checkbox')).toBeChecked();
});

test('an unknown event is refused', async ({ page }) => {
	await login(page);
	const r = await apiAs(page, 'PUT', '/v1/notify/events/nope', { enabled: false });
	expect(r.ok).toBe(false);
	expect(r.error.message).toContain('unknown event');
});

test('one sample arrives as one message', async ({ page }) => {
	await login(page);
	await reset();
	await page.goto('/settings#notifications');
	await page.locator('[data-event="backup_failed"]').getByRole('button', { name: 'Sample' }).click();
	await expect(page.getByRole('status')).toContainText('Sample sent');
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	const [m] = await sent();
	expect(m.text).toMatch(/^❌ <b>Sample: Backup of Jellyfin failed<\/b>/);
	expect(m.parse_mode).toBe('HTML');
});

test('several things at once arrive as one combined message', async ({ page }) => {
	await login(page);
	await reset();
	const r = await apiAs(page, 'POST', '/v1/notify/events/sample', { ids: ['update_failed', 'disk_full', 'app_unhealthy'] });
	expect(r.data.queued).toBe(3);
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBeGreaterThan(0);
	await quiet();
	const all = await sent();
	expect(all).toHaveLength(1);
	expect(all[0].text).toMatch(/^❌ <b>3 notifications from .+<\/b>/);
	expect(all[0].text).toContain('Sample: Disk nearly full');
	expect(all[0].text).toContain('Sample: Jellyfin reports unhealthy');
});

test('a real app update is announced once, and not when its event is off', async ({ page }) => {
	await login(page);
	await reset();
	const start = await apiAs(page, 'POST', '/v1/apps/whoami/update', {});
	expect(start.ok).toBe(true);
	const job = await waitJob(page.request, start.data.job);
	expect(job.status).toBe('succeeded');
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	await quiet();
	const all = await sent();
	expect(all).toHaveLength(1);
	expect(all[0].text).toMatch(/^✅ <b>whoami was updated<\/b>/);

	// Switched off: the same update says nothing.
	await apiAs(page, 'PUT', '/v1/notify/events/update_applied', { enabled: false });
	await reset();
	const again = await apiAs(page, 'POST', '/v1/apps/whoami/update', {});
	await waitJob(page.request, again.data.job);
	await quiet();
	expect(await sent()).toHaveLength(0);
	await apiAs(page, 'PUT', '/v1/notify/events/update_applied', { enabled: true });
});

test('a down Telegram does not break updates, and the error shows in Settings', async ({ page }) => {
	await login(page);
	await reset();
	await control({ send_status: 500 });
	const start = await apiAs(page, 'POST', '/v1/apps/whoami/update', {});
	const job = await waitJob(page.request, start.data.job);
	expect(job.status).toBe('succeeded');
	// The daemon retries in the background (5 s, then 30 s); the first failure is recorded at once.
	await expect
		.poll(async () => (await apiAs(page, 'GET', '/v1/notify')).data.telegram.last_error, { timeout: 30_000 })
		.toContain('fake failure');
	await control({ send_status: null });
});

test('samples are refused without a channel; clean up', async ({ page }) => {
	await login(page);
	await apiAs(page, 'DELETE', '/v1/notify/telegram');
	const r = await apiAs(page, 'POST', '/v1/notify/events/sample', { ids: ['disk_full'] });
	expect(r.ok).toBe(false);
	expect(r.error.message).toContain('Telegram');
});
