import { test, expect } from '@playwright/test';
import { login, apiAs, waitJob } from './helpers';

// Easy Config (app settings form), the time zone picker, and the Defaults card in Settings.
test.describe.configure({ mode: 'serial' });

const APP = 'easytest';
const COMPOSE = `x-hearth:
  title: Easy test
services:
  easytest:
    image: busybox:latest
    command: ["sh", "-c", "sleep 3600"]
    environment:
      TZ: Europe/Amsterdam
      PUID: "1000"
      APP_PASSWORD: hunter2
    ports: ["18099:8080"]
    restart: unless-stopped
`;

test('Easy Config: install a test app with settings', async ({ page }) => {
	await login(page);
	// Start from a fresh copy every run, so an earlier run's changes don't leak in.
	const apps = (await (await page.request.get('/v1/apps')).json()).data as { id: string }[];
	if (apps.some((a) => a.id === APP)) {
		const u = await apiAs(page, 'POST', `/v1/apps/${APP}/uninstall`, {});
		expect(u.ok, JSON.stringify(u)).toBeTruthy();
		await waitJob(page.request, u.data.job);
	}
	{
		const r = await apiAs(page, 'POST', '/v1/apps', { app: APP, compose: COMPOSE });
		expect(r.ok, JSON.stringify(r)).toBeTruthy();
		const job = await waitJob(page.request, r.data.job);
		expect(job.status, JSON.stringify(job)).toBe('succeeded');
	}
	await page.goto(`/apps/${APP}?tab=settings`);
	await expect(page.getByRole('region', { name: 'Easy settings' })).toBeVisible();
	await expect(page.getByLabel(/^TZ/)).toHaveValue('Europe/Amsterdam');
	await expect(page.getByLabel(/^PUID/)).toHaveValue('1000');
	// The secret is hidden until shown.
	await expect(page.getByLabel(/^APP_PASSWORD/)).toHaveJSProperty('type', 'password');
});

test('Easy Config: time zone picker, review in plain words, apply', async ({ page }) => {
	await login(page);
	await page.goto(`/apps/${APP}?tab=settings`);
	const easy = page.getByRole('region', { name: 'Easy settings' });
	await easy.getByLabel('Time zones', { exact: true }).selectOption('Europe/Paris');
	await expect(page.getByLabel(/^TZ/)).toHaveValue('Europe/Paris');
	await easy.getByPlaceholder(/What did you change/).fill('zone to Paris');
	await easy.getByRole('button', { name: 'Review changes' }).click();
	const dialog = page.getByRole('dialog', { name: 'Review settings' });
	await expect(dialog).toContainText('Europe/Amsterdam → Europe/Paris');
	await dialog.getByRole('button', { name: 'Apply' }).click();
	await expect(page.getByRole('status')).toHaveText('Done.', { timeout: 120_000 });
	await page.getByRole('button', { name: 'Close' }).last().click();

	const compose = (await (await page.request.get(`/v1/apps/${APP}/compose`)).json()).data as string;
	expect(compose).toContain('Europe/Paris');
	expect(compose).not.toContain('Europe/Amsterdam');
	// The rest of the file is untouched.
	expect(compose).toContain('sleep 3600');
});

test('Easy Config: a port in use is flagged and blocks review', async ({ page }) => {
	await login(page);
	await page.goto(`/apps/${APP}?tab=settings`);
	const easy = page.getByRole('region', { name: 'Easy settings' });
	const port = easy.getByLabel(/^Port for 8080/);
	// 18081 is the Whoami test app from first-run setup.
	await port.fill('18081');
	await expect(page.getByText('In use', { exact: true })).toBeVisible();
	await expect(page.getByText(/port 18081 is used by Whoami/)).toBeVisible();
	await expect(easy.getByRole('button', { name: 'Review changes' })).toBeDisabled();
	// Typing the original value back is not a change.
	await port.fill('18099');
	await expect(easy.getByRole('button', { name: 'Undo edits' })).toBeDisabled();
	await port.fill('18097');
	await expect(easy.getByRole('button', { name: 'Undo edits' })).toBeEnabled();
	await easy.getByRole('button', { name: 'Undo edits' }).click();
	await expect(port).toHaveValue('18099');
});

test('Easy Config: number fields (port, PUID) apply', async ({ page }) => {
	await login(page);
	await page.goto(`/apps/${APP}?tab=settings`);
	const easy = page.getByRole('region', { name: 'Easy settings' });
	await easy.getByLabel(/^PUID/).fill('1002');
	await easy.getByLabel(/^Port for 8080/).fill('18098');
	await easy.getByRole('button', { name: 'Review changes' }).click();
	const dialog = page.getByRole('dialog', { name: 'Review settings' });
	await dialog.getByRole('button', { name: 'Apply' }).click();
	await expect(page.getByRole('status')).toHaveText('Done.', { timeout: 120_000 });
	await page.getByRole('button', { name: 'Close' }).last().click();

	const compose = (await (await page.request.get(`/v1/apps/${APP}/compose`)).json()).data as string;
	expect(compose).toMatch(/PUID: .?1002/);
	expect(compose).toContain('18098:8080');
});

test('Defaults: save, reject bad values, and offer them in Easy Config', async ({ page }) => {
	await login(page);
	await page.goto('/settings');
	const card = page.locator('#defaults');
	await expect(card.getByRole('heading', { name: 'Defaults' })).toBeVisible();

	// A relative folder path is refused by the server.
	await card.getByRole('button', { name: 'Add a folder' }).click();
	await card.getByLabel('Folder name').fill('movies');
	await card.getByLabel('Folder path').fill('srv/media/movies');
	await card.getByRole('button', { name: 'Save defaults' }).click();
	await expect(card.getByText(/must be an absolute path/)).toBeVisible();

	// A good set of values is saved.
	await card.getByLabel('Folder path').fill('/srv/media/movies');
	await card.getByLabel('Time zones', { exact: true }).selectOption('Europe/Amsterdam');
	await card.getByLabel('User id (PUID)').fill('1001');
	await card.getByRole('button', { name: 'Save defaults' }).click();
	await expect(card.getByText(/^Saved\./)).toBeVisible();

	// Easy Config offers the saved zone where the app's value differs.
	await page.goto(`/apps/${APP}?tab=settings`);
	await page.getByLabel(/^TZ/).fill('Europe/Paris');
	await expect(page.getByRole('button', { name: 'Use default (Europe/Amsterdam)' })).toBeVisible();
	await page.getByRole('button', { name: 'Use default (Europe/Amsterdam)' }).click();
	await expect(page.getByLabel(/^TZ/)).toHaveValue('Europe/Amsterdam');

	// Put the defaults back to empty so other tests see the host's values.
	await page.goto('/settings');
	await card.getByRole('button', { name: 'Remove' }).click();
	await card.getByLabel('User id (PUID)').fill('');
	await card.getByLabel('Time zone', { exact: true }).fill('');
	await card.getByRole('button', { name: 'Save defaults' }).click();
	await expect(card.getByText(/^Saved\./)).toBeVisible();
});

test('remove the Easy Config test app', async ({ page }) => {
	await login(page);
	const r = await apiAs(page, 'POST', `/v1/apps/${APP}/uninstall`, {});
	expect(r.ok, JSON.stringify(r)).toBeTruthy();
	await waitJob(page.request, r.data.job);
});
