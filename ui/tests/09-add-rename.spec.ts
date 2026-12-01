import { test, expect } from '@playwright/test';
import { login, apiAs, waitJob } from './helpers';

test.describe.configure({ mode: 'serial' });

test('add a link through the web page', async ({ page }) => {
	await login(page);
	await page.goto('/apps');
	await page.getByTestId('add-web-app').click();
	await page.getByRole('radio', { name: /A link/ }).check();
	await page.getByLabel('Name').fill('My Router');
	await page.getByLabel('Address').fill('http://127.0.0.1:1');
	await page.getByRole('button', { name: 'Check' }).click();
	await expect(page.getByTestId('add-preview')).toContainText('my-router');
	await page.getByRole('button', { name: 'Add it' }).click();
	await page.waitForURL(/\/apps\/my-router/);
	const r = await apiAs(page, 'POST', '/v1/apps/my-router/uninstall', {});
	expect((await waitJob(page.request, r.data.job)).status).toBe('succeeded');
});

test('a program shows its service file before anything is written', async ({ page }) => {
	await login(page);
	await page.goto('/add');
	await page.getByLabel('Name').fill('Ticker Two');
	await page.getByLabel('Command').fill('/bin/sleep 1000');
	await page.getByLabel('Web page port').fill('18099');
	await page.getByRole('button', { name: 'Check' }).click();
	await expect(page.getByTestId('add-preview')).toContainText('ExecStart=/bin/sleep 1000');
});

test('rename a store app and back', async ({ page }) => {
	await login(page);
	await apiAs(page, 'POST', '/v1/store/refresh', {});
	const i = await apiAs(page, 'POST', '/v1/store/apps/org.example.helper/install', { name: 'helper' });
	expect((await waitJob(page.request, i.data.job)).status).toBe('succeeded');

	await page.goto('/apps/helper?tab=settings');
	const card = page.getByTestId('rename-card');
	await card.getByLabel('New ID').fill('helper-renamed');
	await card.getByRole('button', { name: 'Check' }).click();
	await expect(card).toContainText('check its health');
	await card.getByRole('button', { name: 'Rename to helper-renamed' }).click();
	await page.waitForURL(/\/apps\/helper-renamed/, { timeout: 120_000 });

	const apps = await apiAs(page, 'GET', '/v1/apps');
	const ids = apps.data.map((a: { id: string }) => a.id);
	expect(ids).toContain('helper-renamed');
	expect(ids).not.toContain('helper');

	const r = await apiAs(page, 'POST', '/v1/apps/helper-renamed/uninstall', { delete_data: true });
	expect((await waitJob(page.request, r.data.job)).status).toBe('succeeded');
});
