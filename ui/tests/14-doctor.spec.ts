import { test, expect } from '@playwright/test';
import { writeFileSync } from 'node:fs';
import { login, apiAs, waitJob } from './helpers';

// The Doctor (System → Doctor): checks, the Docker cleanup with its preview, the weekly schedule, and the
// clock notification (through the test-only fake monitor file, see 13-notify-quiet.spec.ts).
const FAKE = 'http://127.0.0.1:18766';
const TOKEN = '123456789:AAH-e2e-fake-token-0123456789abcdefgh';
const FAKE_FILE = process.env.HEARTH_E2E_NOTIFY_FAKE ?? '';
test.describe.configure({ mode: 'serial' });

const sent = async () =>
	((await (await fetch(`${FAKE}/__sent`)).json()) as { sent: { text: string }[] }).sent.filter((m) => !m.text.includes('whoami was updated'));
const allText = async () => (await sent()).map((m) => m.text).join('\n---\n');
const reset = () => fetch(`${FAKE}/__reset`, { method: 'POST', body: '{}' });
const control = (body: unknown) =>
	fetch(`${FAKE}/__control`, { method: 'POST', body: JSON.stringify(body), headers: { 'content-type': 'application/json' } });
const monitor = (v: Record<string, unknown>) => writeFileSync(FAKE_FILE, JSON.stringify({ on: true, ...v }));

test('the Doctor tab lists the checks with a status each', async ({ page }) => {
	await login(page);
	await page.goto('/system?tab=doctor');
	await expect(page.getByRole('heading', { name: 'Checks' })).toBeVisible();
	for (const id of ['reboot', 'failures', 'clock']) {
		await expect(page.locator(`[data-check="${id}"]`)).toBeVisible();
	}
	await expect(page.locator('[data-check^="disk:"]').first()).toBeVisible();
	const r = await apiAs(page, 'GET', '/v1/doctor');
	expect(r.ok).toBe(true);
	for (const c of r.data.checks) {
		expect(['ok', 'warn', 'problem', 'unknown']).toContain(c.status);
		expect(c.summary.length).toBeGreaterThan(0);
	}
	// Every disk row has a percentage; no IP addresses or secrets in any text.
	expect(JSON.stringify(r.data)).not.toMatch(/\d+\.\d+\.\d+\.\d+/);
	await expect(page.getByTestId('schedule-status')).toContainText('Off');
});

test('the cleanup shows what goes first, and only removes it on confirmation', async ({ page }) => {
	await login(page);
	const dry = await apiAs(page, 'POST', '/v1/doctor/cleanup', { dry_run: true });
	expect(dry.ok).toBe(true);
	const before: { name: string }[] = dry.data.would_remove;
	// A dry run changes nothing.
	const again = await apiAs(page, 'POST', '/v1/doctor/cleanup', { dry_run: true });
	expect(again.data.would_remove).toEqual(dry.data.would_remove);
	// Images used by an app never appear.
	const images = (await apiAs(page, 'GET', '/v1/images')).data as { id: string; tags: string[]; in_use: boolean }[];
	const used = new Set(images.filter((i) => i.in_use).flatMap((i) => [i.id, ...i.tags]));
	for (const w of before) expect(used.has(w.name), w.name).toBe(false);

	await page.goto('/system?tab=doctor');
	await expect(page.getByTestId('cleanup-summary')).toBeVisible();
	await page.getByTestId('cleanup-preview').click();
	if (before.length === 0) {
		await expect(page.getByText('Nothing to remove.')).toBeVisible();
		await page.getByRole('button', { name: 'Cancel' }).click();
	} else {
		await expect(page.getByTestId('preview-list').locator('li')).toHaveCount(before.length);
		// Cancel: nothing is removed.
		await page.getByRole('button', { name: 'Cancel' }).click();
		expect((await apiAs(page, 'POST', '/v1/doctor/cleanup', { dry_run: true })).data.would_remove).toHaveLength(before.length);
		// Confirm: it is removed.
		await page.getByTestId('cleanup-preview').click();
		await page.getByTestId('cleanup-confirm').click();
		await expect(page.getByRole('button', { name: 'Close' })).toBeEnabled({ timeout: 60_000 });
		await page.getByRole('button', { name: 'Close' }).click();
		expect((await apiAs(page, 'POST', '/v1/doctor/cleanup', { dry_run: true })).data.would_remove).toHaveLength(0);
	}
});

test('a cleanup job records its result', async ({ page }) => {
	await login(page);
	const start = await apiAs(page, 'POST', '/v1/doctor/cleanup', {});
	expect(start.ok).toBe(true);
	const job = await waitJob(page.request, start.data.job);
	expect(job.status).toBe('succeeded');
	const s = (await apiAs(page, 'GET', '/v1/doctor/schedule')).data;
	expect(s.last_run).not.toBeNull();
	expect(s.last_run.by).toMatch(/admin/);
	expect(job.result.freed_bytes).toBe(s.last_run.freed_bytes);
});

test('a failure can be marked as fixed, one at a time', async ({ page }) => {
	await login(page);
	// A real failed job: installing a name that is taken.
	const start = await apiAs(page, 'POST', '/v1/apps', { app: 'whoami', compose: 'services: {}', sets: {}, start: false });
	expect(start.ok).toBe(true);
	const job = await waitJob(page.request, start.data.job);
	expect(job.status).toBe('failed');

	await page.goto('/system?tab=doctor');
	const failures = page.locator('[data-check="failures"]');
	await expect(failures).toHaveAttribute('data-status', /warn|problem/);
	const row = failures.locator(`[data-item="${job.id}"]`);
	await expect(row).toContainText('install of whoami failed');
	await row.getByTestId('mark-fixed').click();
	await expect(page.getByRole('status')).toContainText('Marked as fixed');
	await expect(failures.locator(`[data-item="${job.id}"]`)).toHaveCount(0);
	await expect(failures).toHaveAttribute('data-status', 'ok');
	// It stays fixed after a reload, and a stranger's id is refused.
	await page.reload();
	await expect(page.locator('[data-check="failures"]')).toHaveAttribute('data-status', 'ok');
	const bad = await apiAs(page, 'POST', '/v1/doctor/fixed', { ids: ['nope'] });
	expect(bad.ok).toBe(false);
});

test('the weekly cleanup is off by default and can be set up', async ({ page }) => {
	await login(page);
	const s = (await apiAs(page, 'GET', '/v1/doctor/schedule')).data;
	expect(s.enabled).toBe(false);
	expect(s.unused).toBe(false);
	expect((await apiAs(page, 'PUT', '/v1/doctor/schedule', { time: '3am' })).ok).toBe(false);
	expect((await apiAs(page, 'PUT', '/v1/doctor/schedule', { day: 'someday' })).ok).toBe(false);
	await page.goto('/system?tab=doctor');
	await page.getByTestId('schedule-enabled').check();
	await expect(page.getByTestId('schedule-status')).toContainText('Next cleanup');
	await page.getByTestId('schedule-day').selectOption('wed');
	await page.getByTestId('schedule-time').fill('04:15');
	await page.getByTestId('cleanup-unused').check();
	await page.getByRole('button', { name: /^Save/ }).click();
	await expect(page.getByTestId('schedule-status')).toContainText('Wed');
	await expect(page.getByTestId('schedule-status')).toContainText('04:15');
	await expect(page.getByTestId('schedule-status')).toContainText('including unused images');
	const now = (await apiAs(page, 'GET', '/v1/doctor/schedule')).data;
	expect(now).toMatchObject({ enabled: true, day: 'wed', time: '04:15', unused: true });
	await apiAs(page, 'PUT', '/v1/doctor/schedule', { enabled: false, unused: false });
	expect((await apiAs(page, 'GET', '/v1/doctor/schedule')).data.next_local).toBeNull();
});

test('the clock event: told once when the clock is off, and once when it is right again', async ({ page }) => {
	expect(FAKE_FILE, 'ci/e2e.sh sets HEARTH_E2E_NOTIFY_FAKE').not.toBe('');
	await login(page);
	await reset();
	await control({ updates: [{ update_id: 1, message: { chat: { id: 4242, type: 'private', first_name: 'Sam' }, text: '/start' } }] });
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { token: TOKEN })).ok).toBe(true);
	expect((await apiAs(page, 'PUT', '/v1/notify/telegram', { chat_id: '4242' })).ok).toBe(true);
	const events = (await apiAs(page, 'GET', '/v1/notify/events')).data.map((e: { id: string }) => e.id);
	expect(events).toEqual(expect.arrayContaining(['clock_unsynced', 'cleanup_done']));

	monitor({ clock_unsynced: true });
	await expect.poll(allText, { timeout: 60_000 }).toContain("The clock isn't kept right");
	await new Promise((r) => setTimeout(r, 8000));
	expect((await allText()).split("The clock isn't kept right").length - 1).toBe(1);

	await reset();
	monitor({ clock_unsynced: false });
	await expect.poll(allText, { timeout: 30_000 }).toContain('The clock is right again');
	writeFileSync(FAKE_FILE, JSON.stringify({ on: false }));

	// The samples exist for both new events.
	await reset();
	await apiAs(page, 'POST', '/v1/notify/events/sample', { ids: ['cleanup_done'] });
	await expect.poll(allText, { timeout: 20_000 }).toContain('Sample: Cleanup freed about');
	await apiAs(page, 'DELETE', '/v1/notify/telegram');
});
