import { test, expect } from '@playwright/test';
import { ADMIN, login } from './helpers';

// "Add to Hearth" links: /link opens the matching page of this Hearth and never acts on its own.
// Uses the signed test catalog from ci/store-fixture. Nothing is installed here.
test.describe.configure({ mode: 'serial' });

test('an install link opens the store page with add-ons and options preselected', async ({ page }) => {
	await login(page);
	await apiRefresh(page);
	await page.goto('/link?type=install&entry=org.example.whoami&addons=org.example.helper&opt.greeting=verbose&junk=1');
	await page.waitForURL(/\/store\/org\.example\.whoami\?/);
	await expect(page.getByRole('heading', { name: 'Whoami' })).toBeVisible();
	await expect(page.getByLabel('Verbose logging')).toBeChecked();
	await expect(page.getByTestId('addons').getByRole('checkbox')).toBeChecked();
	// The link only opened the plan: the person still has to press the install button.
	await expect(page.getByTestId('install-button')).toBeVisible();
	// Unknown parameters are dropped on the way.
	expect(page.url()).not.toContain('junk');
});

test('unknown add-ons and options in a link are ignored', async ({ page }) => {
	await login(page);
	await page.goto('/link?type=install&entry=org.example.whoami&addons=org.example.nope&opt.greeting=nope&opt.other=x');
	await page.waitForURL(/\/store\/org\.example\.whoami\?/);
	await expect(page.getByLabel('Verbose logging')).not.toBeChecked();
	await expect(page.getByTestId('addons').getByRole('checkbox')).not.toBeChecked();
});

test('a settings link opens Settings at the right section', async ({ page }) => {
	await login(page);
	await page.goto('/link?type=settings&section=https');
	await page.waitForURL(/\/settings#https$/);
	await expect(page.locator('#https')).toBeVisible();
});

test('a bad link changes nothing and says so', async ({ page }) => {
	await login(page);
	await page.goto('/link?type=install&entry=../etc/passwd');
	await expect(page.getByRole('alert')).toContainText('Nothing was changed');
	await page.goto('/link?type=bogus');
	await expect(page.getByRole('alert')).toContainText('not known');
	await expect(page).toHaveURL(/\/link\?/);
});

test('a third-party store link is refused with a warning', async ({ page }) => {
	await login(page);
	await page.goto('/link?type=store_add&url=' + encodeURIComponent('https://example.org/store/'));
	await expect(page.getByRole('alert')).toContainText('Not from the official store');
	await expect(page.getByRole('alert')).toContainText('nothing was changed');
	await page.goto('/link?type=store_add&url=' + encodeURIComponent('http://example.org/'));
	await expect(page.getByRole('alert')).toContainText('no valid https address');
});

test('a link survives signing in', async ({ page }) => {
	await page.goto('/link?type=install&entry=org.example.whoami&addons=org.example.helper');
	await page.waitForURL(/\/login\?next=/);
	await page.getByLabel('Username').fill(ADMIN.username);
	await page.getByLabel('Password').fill(ADMIN.password);
	await page.getByRole('button', { name: 'Sign in' }).click();
	await page.waitForURL(/\/store\/org\.example\.whoami\?addons=org\.example\.helper/);
	await expect(page.getByTestId('addons').getByRole('checkbox')).toBeChecked();
});

async function apiRefresh(page: import('@playwright/test').Page) {
	const me = await (await page.request.get('/v1/auth/me')).json();
	await page.request.post('/v1/store/refresh', { headers: { 'x-hearth-csrf': me.data.csrf } });
}
