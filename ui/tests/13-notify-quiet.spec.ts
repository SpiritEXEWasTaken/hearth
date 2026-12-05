import { test, expect, type Page } from '@playwright/test';
import { writeFileSync } from 'node:fs';
import { login, apiAs } from './helpers';

// Notifications batch 3: quiet hours, the weekly digest, and the monitor-driven events (through the
// test-only fake file). Talks to the FAKE Telegram server (ci/fake-telegram.py). The daemon runs with
// a fixed clock (HEARTH_NOTIFY_FAKE_NOW, Sunday 2026-12-06 12:00 UTC), HEARTH_NOTIFY_FLUSH_SECS=2 and
// HEARTH_NOTIFY_MONITOR_SECS=2.
const FAKE = 'http://127.0.0.1:18766';
const TOKEN = '123456789:AAH-e2e-fake-token-0123456789abcdefgh';
const FAKE_FILE = process.env.HEARTH_E2E_NOTIFY_FAKE ?? '';
test.describe.configure({ mode: 'serial' });

type Sent = { text: string; disable_notification: boolean };
// Spec 12 leaves a delayed retry of "whoami was updated" behind (its Telegram-down test); it is not ours.
const sent = async () =>
	((await (await fetch(`${FAKE}/__sent`)).json()) as { sent: Sent[] }).sent.filter((m) => !m.text.includes('whoami was updated'));
const allText = async () => (await sent()).map((m) => m.text).join('\n---\n');
const reset = () => fetch(`${FAKE}/__reset`, { method: 'POST', body: '{}' });
const control = (body: unknown) =>
	fetch(`${FAKE}/__control`, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } });
const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));
const monitor = (v: Record<string, unknown>) => writeFileSync(FAKE_FILE, JSON.stringify({ on: true, ...v }));
const monitorOff = () => writeFileSync(FAKE_FILE, JSON.stringify({ on: false }));

const schedule = async (page: Page) => (await apiAs(page, 'GET', '/v1/notify/schedule')).data;
const hm = (m: number) => {
	const x = ((m % 1440) + 1440) % 1440;
	return `${String(Math.floor(x / 60)).padStart(2, '0')}:${String(x % 60).padStart(2, '0')}`;
};
/** A quiet window that covers the server's (fixed) "now", whatever its time zone. */
async function quietAroundNow(page: Page, enabled = true) {
	const { now_local } = await schedule(page);
	const [h, m] = now_local.split(':').map(Number);
	const now = h * 60 + m;
	const r = await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { enabled, from: hm(now - 60), to: hm(now + 60) });
	expect(r.ok).toBe(true);
	return r.data;
}
const sample = (page: Page, ids: string[]) => apiAs(page, 'POST', '/v1/notify/events/sample', { ids });

test.beforeAll(() => {
	expect(FAKE_FILE, 'ci/e2e.sh sets HEARTH_E2E_NOTIFY_FAKE').not.toBe('');
	monitorOff();
});

test('set up a channel', async ({ page }) => {
	await login(page);
	await reset();
	await control({ updates: [{ update_id: 1, message: { chat: { id: 4242, type: 'private', first_name: 'Sam' }, text: '/start' } }] });
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { token: TOKEN })).ok).toBe(true);
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { chat_id: '4242' })).ok).toBe(true);
});

test('quiet hours and the digest are off by default, and bad input is refused', async ({ page }) => {
	await login(page);
	const s = await schedule(page);
	expect(s.quiet.enabled).toBe(false);
	expect(s.quiet.active).toBe(false);
	expect(s.digest.enabled).toBe(false);
	expect(s.digest.next_at).toBeNull();
	expect(s.quiet.urgent_events).toEqual(['update_failed', 'app_unhealthy', 'backup_failed', 'disk_full']);
	for (const bad of [{ from: '25:00' }, { to: '7:00' }, { from: '08:00', to: '08:00' }]) {
		const r = await apiAs(page, 'PUT', '/v1/notify/quiet-hours', bad);
		expect(r.ok, JSON.stringify(bad)).toBe(false);
	}
	expect((await apiAs(page, 'PUT', '/v1/notify/digest', { day: 'someday' })).ok).toBe(false);
	expect((await apiAs(page, 'PUT', '/v1/notify/digest', { time: '9am' })).ok).toBe(false);
	await page.goto('/settings#notifications');
	await expect(page.getByTestId('quiet-enabled')).not.toBeChecked();
	await expect(page.getByTestId('digest-enabled')).not.toBeChecked();
	await expect(page.getByTestId('quiet-status')).toContainText('Off');
});

test('during quiet hours urgent messages go through and the rest waits for the morning', async ({ page }) => {
	await login(page);
	await reset();
	await page.goto('/settings#notifications');
	// Set the window through the page.
	const { now_local } = await schedule(page);
	const [h, m] = now_local.split(':').map(Number);
	await page.getByTestId('quiet-from').fill(hm(h * 60 + m - 60));
	await page.getByTestId('quiet-to').fill(hm(h * 60 + m + 60));
	await page.getByRole('button', { name: 'Save times' }).click();
	await expect(page.getByRole('status')).toContainText('Quiet hours saved');
	await page.getByTestId('quiet-enabled').check();
	await expect(page.getByTestId('quiet-status')).toContainText('Quiet right now');

	// Urgent: arrives, with sound.
	await sample(page, ['backup_failed']);
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	expect((await sent())[0].disable_notification).toBe(false);

	// Not urgent: held.
	await sample(page, ['reboot_pending', 'updates_available']);
	await wait(6000);
	expect(await sent()).toHaveLength(1);
	await page.reload();
	await expect(page.getByTestId('quiet-held')).toContainText('2 messages waiting');

	// "Silent urgent": still arrives at once, without a sound.
	await page.getByTestId('quiet-silent').check();
	await expect.poll(async () => (await schedule(page)).quiet.silent_urgent).toBe(true);
	await sample(page, ['disk_full']);
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(2);
	expect((await sent())[1].disable_notification).toBe(true);
	expect((await sent())[1].text).toContain('Sample: Disk nearly full');

	// Quiet hours end: the held messages arrive as one.
	await page.getByTestId('quiet-enabled').uncheck();
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(3);
	await wait(4000);
	const all = await sent();
	expect(all).toHaveLength(3);
	expect(all[2].text).toMatch(/^⚠️ <b>While you were away: 2 notifications from .+<\/b>/);
	expect(all[2].text).toContain('Sample: A reboot is needed');
	expect(all[2].text).toContain('Sample: 2 update(s) waiting');
	await expect.poll(async () => (await schedule(page)).quiet.held).toBe(0);
	await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { silent_urgent: false });
});

test('a quiet window that has not started yet holds nothing back', async ({ page }) => {
	await login(page);
	await reset();
	const { now_local } = await schedule(page);
	const [h, m] = now_local.split(':').map(Number);
	const r = await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { enabled: true, from: hm(h * 60 + m + 120), to: hm(h * 60 + m + 240) });
	expect(r.data.quiet.active).toBe(false);
	await sample(page, ['reboot_pending']);
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { enabled: false });
});

test('the monitor events fire end to end, once each, and recover', async ({ page }) => {
	await login(page);
	await reset();
	monitor({
		apps: { jellyfin: 'reports unhealthy' },
		disks: { '/data': 93 },
		reboot: true,
		certs: { 'home.example': 5 },
		update_apps: ['Jellyfin'],
		update_system: 2
	});
	await expect.poll(allText, { timeout: 40_000 }).toContain('jellyfin reports unhealthy');
	await wait(5000);
	const text = await allText();
	expect(text).toContain('Disk nearly full');
	expect(text).toContain('/data is 93% full');
	expect(text).toContain('A reboot is needed');
	expect(text).toContain('Certificate for home.example expires in 5 days');
	expect(text).toContain('3 update(s) waiting');
	// Each problem is told once, however many rounds the monitor ran.
	await wait(6000);
	const again = await allText();
	for (const once of ['jellyfin reports unhealthy', 'Disk nearly full', 'A reboot is needed', 'Certificate for home.example expires', 'update(s) waiting']) {
		expect(again.split(once).length - 1, once).toBe(1);
	}

	// Everything is fine again: one recovery each (a cleared reboot and updates say nothing).
	await reset();
	monitor({ apps: {}, disks: { '/data': 50 }, reboot: false, certs: { 'home.example': 60 }, update_apps: [], update_system: 0 });
	await expect.poll(allText, { timeout: 40_000 }).toContain('jellyfin is healthy again');
	await wait(5000);
	const fine = await allText();
	expect(fine).toContain('Disk space is back to normal');
	expect(fine).toContain('Certificate for home.example was renewed');
	expect(fine).not.toContain('reboot');
	monitorOff();
	await wait(3000);
});

test('a problem that came and went during quiet hours becomes one line in the morning', async ({ page }) => {
	await login(page);
	await reset();
	await quietAroundNow(page);
	// A certificate problem (not urgent) is held; an app problem (urgent) is not.
	monitor({ certs: { 'a.example': 3 }, apps: { immich: 'reports unhealthy' } });
	await expect.poll(allText, { timeout: 40_000 }).toContain('immich reports unhealthy');
	await expect.poll(async () => (await schedule(page)).quiet.held, { timeout: 20_000 }).toBe(1);
	expect(await allText()).not.toContain('a.example');
	// It heals while it is still quiet.
	monitor({ certs: { 'a.example': 90 }, apps: { immich: 'reports unhealthy' } });
	await expect.poll(async () => (await schedule(page)).quiet.held, { timeout: 20_000 }).toBe(1);
	await wait(4000);
	expect(await allText()).not.toContain('a.example');
	// The app recovers too (its recovery waits as well, because recoveries are not urgent).
	monitor({ certs: { 'a.example': 90 }, apps: {} });
	await expect.poll(async () => (await schedule(page)).quiet.held, { timeout: 20_000 }).toBe(2);
	monitorOff();
	await reset();
	await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { enabled: false });
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	await wait(4000);
	const all = await sent();
	expect(all).toHaveLength(1);
	expect(all[0].text).toContain('While you were away');
	expect(all[0].text).toContain('Certificate for a.example had a problem and recovered');
	expect(all[0].text).toContain('immich is healthy again');
	expect(all[0].text).not.toContain('expires in');
});

test('the weekly digest: settings, next time, and "Send one now" (even in quiet hours)', async ({ page }) => {
	await login(page);
	await reset();
	await page.goto('/settings#notifications');
	const s = await schedule(page);
	await page.getByTestId('digest-enabled').check();
	await expect(page.getByTestId('digest-status')).toContainText('Next digest');
	// The clock is fixed at Sunday 12:00 UTC; the default is Sunday 09:00, so the next one is a week away or later today.
	const next = (await schedule(page)).digest;
	expect(next.enabled).toBe(true);
	expect(next.next_at).toBeGreaterThan(1796558400);
	expect(next.next_at - 1796558400).toBeLessThanOrEqual(8 * 86400);
	await page.getByTestId('digest-day').selectOption('wed');
	await page.getByTestId('digest-time').fill('18:30');
	await page.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(page.getByTestId('digest-status')).toContainText('Wed');
	await expect(page.getByTestId('digest-status')).toContainText('18:30');
	expect(s.weekday).toMatch(/^(mon|tue|wed|thu|fri|sat|sun)$/);

	// Quiet hours on: "Send one now" still goes through, as its own message.
	await quietAroundNow(page);
	await page.getByTestId('digest-now').click();
	await expect(page.getByRole('status')).toContainText('Digest sent');
	await expect.poll(async () => (await sent()).length, { timeout: 20_000 }).toBe(1);
	const m = (await sent())[0].text;
	expect(m).toMatch(/^(ℹ️|⚠️) <b>Weekly report for .+<\/b>/u);
	for (const part of ['Updates:', 'Disk ', 'Backups:', 'Reboot:', 'Failures this week:']) expect(m, part).toContain(part);
	expect(m).not.toMatch(/\d+\.\d+\.\d+\.\d+/);
	expect(m).not.toContain(TOKEN);

	await apiAs(page, 'PUT', '/v1/notify/quiet-hours', { enabled: false });
	await apiAs(page, 'PUT', '/v1/notify/digest', { enabled: false });
	expect((await schedule(page)).digest.next_at).toBeNull();
});

test('a digest needs a channel; clean up', async ({ page }) => {
	await login(page);
	const r = await apiAs(page, 'DELETE', '/v1/notify/telegram');
	expect(r.ok).toBe(true);
	// Without a channel there is nothing to send a digest to.
	const d = await apiAs(page, 'POST', '/v1/notify/digest/send', {});
	expect(d.ok).toBe(false);
	expect(d.error.message).toContain('Telegram');
});
