import { test, expect } from '@playwright/test';
import { login, apiAs, waitJob } from './helpers';

// Uses the signed test catalog from ci/store-fixture (served by ci/e2e.sh).
test.describe.configure({ mode: 'serial' });

test('store lists the catalog, searches and filters', async ({ page }) => {
	await login(page);
	await apiAs(page, 'POST', '/v1/store/refresh', {});
	await page.goto('/store');
	await expect(page.getByTestId('store-card')).toHaveCount(4);
	await expect(page.getByText('signed and checked by Hearth')).toBeVisible();
	await page.getByLabel('Search the store').fill('request');
	await expect(page.getByTestId('store-card')).toHaveCount(1);
	await page.getByLabel('Search the store').fill('');
	await page.getByRole('button', { name: 'Network & DNS' }).click();
	await expect(page.getByTestId('store-card')).toHaveCount(1);
	await expect(page.getByTestId('store-card')).toContainText('Port Clash');
});

test('a port clash blocks the install and says why', async ({ page }) => {
	await login(page);
	await page.goto('/store/org.example.dnsblock');
	await expect(page.getByTestId('host-checks')).toContainText('port 18081/tcp is already in use');
	await expect(page.getByTestId('install-button')).toBeDisabled();
	await expect(page.getByTestId('install-button')).toContainText("Can't install");
});

test('install a store app with an option, then see its notes and sign-in details', async ({ page }) => {
	await login(page);
	await page.goto('/store/org.example.whoami');
	await expect(page.getByRole('heading', { name: 'Whoami' })).toBeVisible();
	await expect(page.getByTestId('content-notice')).toContainText('No test data');
	await expect(page.getByRole('img', { name: 'The test page' })).toBeVisible();
	// "whoami" is taken by the test app, so the store suggests another name.
	await expect(page.getByLabel('Name on this server')).toHaveValue('whoami-2');
	await page.getByLabel('Verbose logging').check();
	await expect(page.getByTestId('host-checks')).toContainText('Web page: port 18082/tcp is free');
	await page.getByTestId('addons').getByRole('checkbox').check();
	// Guided setup: a bad password blocks the install, a good one is saved and shown later.
	const account = page.getByTestId('setup-account');
	await expect(account.getByLabel('Username')).toHaveValue('admin');
	await account.getByLabel('Password').fill('short');
	await expect(page.getByTestId('host-checks')).toContainText('Password: use 8 to 128 characters');
	await expect(page.getByTestId('install-button')).toBeDisabled();
	await account.getByLabel('Password').fill('a long test password');
	await expect(page.getByTestId('setup-steps')).toContainText('creating your account');
	await page.getByTestId('install-button').click();
	await page.waitForURL(/\/apps\/whoami-2\?installed=1/, { timeout: 180_000 });
	const card = page.getByTestId('store-card');
	await expect(card).toContainText('Installed. Here');
	await expect(card).toContainText('Open the page to see your request.');
	await card.getByRole('button', { name: 'Show sign-in details' }).click();
	await expect(card).toContainText('Secret word');
	await expect(card).toContainText('a long test password');
	await expect(card.getByTestId('setup-status')).toContainText('Hearth finished the first-run setup.');
	await expect(card).toContainText('Point your devices at');
	const again = await apiAs(page, 'POST', '/v1/apps/whoami-2/setup', {});
	const rerun = await waitJob(page.request, again.data.job);
	expect(rerun.status).toBe('succeeded');
	expect(JSON.stringify(rerun)).not.toContain('a long test password');
	const addons = page.getByTestId('addons-card');
	await expect(addons).toContainText('Installed: helper');
	await page.goto('/apps/helper');
	await expect(page.getByTestId('addons-card')).toContainText('An add-on of whoami-2');
	const fields = await apiAs(page, 'GET', '/v1/apps/whoami-2/easy');
	expect(JSON.stringify(fields)).toContain('Server name');
	const folders = await apiAs(page, 'GET', '/v1/folders?path=/usr');
	expect(folders.data.folders).toContain('share');
	const compose = await apiAs(page, 'GET', '/v1/apps/whoami-2/compose');
	expect(JSON.stringify(compose)).toContain('--verbose');
	await page.goto('/store');
	await expect(page.getByTestId('store-card').filter({ hasText: 'Whoami' })).toContainText('Installed');
});

test('remove the add-on, then the store app, from the web UI', async ({ page }) => {
	test.setTimeout(180_000);
	await login(page);
	await page.goto('/apps/whoami-2');
	const addons = page.getByTestId('addons-card');
	await addons.getByRole('button', { name: 'Remove…' }).click();
	let dialog = page.getByRole('dialog', { name: /^Uninstall helper\?$/i });
	await expect(dialog).toContainText('stops and removes its containers');
	await dialog.getByRole('checkbox').check();
	// Deleting data needs the app's name typed in.
	const go = dialog.getByRole('button', { name: 'Uninstall and delete data' });
	await expect(go).toBeDisabled();
	await dialog.getByLabel('Type the app name to confirm').fill('helper');
	await go.click();
	const jobDialog = page.getByRole('dialog', { name: /^Uninstalling helper$/i });
	await expect(jobDialog.getByRole('status')).toHaveText('Done.', { timeout: 120_000 });
	await jobDialog.getByRole('button', { name: 'Close' }).last().click();
	await expect(addons.getByRole('link', { name: 'Add…' })).toBeVisible();
	const left = await apiAs(page, 'GET', '/v1/apps/whoami-2/addons');
	expect(left.data.installed).toEqual([]);

	const card = page.getByTestId('uninstall-card');
	await card.getByRole('button', { name: 'Uninstall…' }).click();
	dialog = page.getByRole('dialog', { name: /^Uninstall whoami\?$/i });
	await expect(dialog).toContainText('Its data is kept');
	await dialog.getByRole('checkbox').check();
	await dialog.getByLabel('Type the app name to confirm').fill('whoami-2');
	await dialog.getByRole('button', { name: 'Uninstall and delete data' }).click();
	await page.waitForURL(/\/apps$/, { timeout: 120_000 });
	const apps = await apiAs(page, 'GET', '/v1/apps');
	expect(JSON.stringify(apps)).not.toContain('"whoami-2"');
});

test('the model picker offers what fits, and downloads the ticked models', async ({ page }) => {
	test.setTimeout(300_000); // the install pulls the test image, which can take a while
	await login(page);
	await page.goto('/store/org.example.models');
	const models = page.getByTestId('setup-models');
	await expect(models).toContainText('Recommended');
	await expect(models.getByTestId('model-gemma3:12b')).toContainText('Too big');
	await expect(models.getByTestId('model-gemma3:12b').getByRole('checkbox')).toBeDisabled();
	// Nothing is ticked for you: the install waits for a choice.
	await expect(models.getByTestId('model-qwen3:4b').getByRole('checkbox')).not.toBeChecked();
	await expect(page.getByTestId('install-button')).toBeDisabled();
	await expect(page.getByTestId('host-checks')).toContainText('Pick at least one model');
	await models.getByTestId('model-qwen3:4b').getByRole('checkbox').check();
	await models.getByTestId('model-llama3.2:3b').getByRole('checkbox').check();
	await expect(page.getByTestId('install-button')).toBeEnabled();
	await expect(page.getByTestId('setup-steps')).toContainText('downloading the models you picked');
	await page.getByTestId('install-button').click();
	await page.waitForURL(/\/apps\/models\?installed=1/, { timeout: 180_000 });
	const card = page.getByTestId('store-card');
	await expect(card.getByTestId('setup-status')).toContainText('Hearth finished the first-run setup.');
});
