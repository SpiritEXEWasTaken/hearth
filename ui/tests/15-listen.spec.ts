import { test, expect, request as pwRequest } from '@playwright/test';
import { apiAs, login } from './helpers';

// Where the web UI listens. ci/e2e.sh runs the daemon with --web-listen 127.0.0.1:9443 and a short
// trial (HEARTH_WEB_LISTEN_CONFIRM_SECS), so an unconfirmed change goes back within seconds.
test.describe.configure({ mode: 'serial' });

const BASE = process.env.HEARTH_E2E_URL ?? 'https://127.0.0.1:9443';

/** Whether a brand-new connection to `base` gets an answer (not the browser's open one). */
async function reachable(base: string) {
	const ctx = await pwRequest.newContext({ ignoreHTTPSErrors: true });
	try {
		return (await ctx.get(`${base}/ca.crt`, { timeout: 3000 })).ok();
	} catch {
		return false;
	} finally {
		await ctx.dispose();
	}
}

test('plain http:// on the redirect port goes on to HTTPS', async ({ page }) => {
	const ctx = await pwRequest.newContext({ ignoreHTTPSErrors: true });
	const r = await ctx.get('http://127.0.0.1:9080/settings?tab=x', { maxRedirects: 0 });
	expect(r.status()).toBe(308);
	expect(r.headers()['location']).toBe('https://127.0.0.1:9443/settings?tab=x');
	const followed = await ctx.get('http://127.0.0.1:9080/ca.crt');
	expect(followed.ok()).toBe(true);
	await ctx.dispose();
	await login(page);
	await page.goto('/settings');
	await expect(page.getByTestId('redirect-note')).toContainText('sends browsers on to HTTPS');
});

test('choose addresses, keep them, and go back to every address', async ({ page }) => {
	await login(page);
	await page.goto('/settings');
	const card = page.getByTestId('listen-card');
	await expect(card.getByLabel('Every address')).toBeChecked();
	await card.getByLabel('Only these:').check();
	const mine = card.locator('label').filter({ hasText: '127.0.0.1' });
	await expect(mine).toContainText('you are using this one');
	await mine.getByRole('checkbox').uncheck();
	await expect(card).toContainText('this page stops working after saving');
	await mine.getByRole('checkbox').check();
	await expect(card).not.toContainText('this page stops working after saving');
	await card.getByRole('button', { name: 'Save addresses' }).click();
	await expect(card.getByRole('status')).toContainText('on trial');
	await card.getByRole('button', { name: 'Keep these addresses' }).click();
	await expect(card.getByRole('status')).toHaveCount(0);
	const kept = await apiAs(page, 'GET', '/v1/web/listen');
	expect(kept.data.chosen).toContain('127.0.0.1');
	expect(kept.data.pending_until).toBeNull();
	expect(await reachable(BASE)).toBe(true);

	await card.getByLabel('Every address').check();
	await card.getByRole('button', { name: 'Save addresses' }).click();
	// Going back to every address can't lock anyone out, so there's no trial.
	await expect(card.getByRole('button', { name: 'Save addresses' })).toHaveCount(0);
	await expect(card.getByRole('status')).toHaveCount(0);
	expect((await apiAs(page, 'GET', '/v1/web/listen')).data.chosen).toBeNull();
});

test('an unconfirmed change that cuts off this address goes back on its own', async ({ page }) => {
	test.setTimeout(90_000);
	await login(page);
	const bad = await apiAs(page, 'PUT', '/v1/web/listen', { addresses: ['192.0.2.1'] });
	expect(bad.ok).toBe(false); // not an address of this server
	const r = await apiAs(page, 'PUT', '/v1/web/listen', { addresses: ['::1'] });
	test.skip(!r.ok, 'no IPv6 loopback on this machine');
	expect(r.data.pending_until).not.toBeNull();
	expect(await reachable(BASE)).toBe(false);
	await expect.poll(() => reachable(BASE), { timeout: 60_000, intervals: [1000] }).toBe(true);
	await page.goto('/settings');
	const v = await apiAs(page, 'GET', '/v1/web/listen');
	expect(v.data.chosen).toBeNull();
	expect(v.data.pending_until).toBeNull();
});
