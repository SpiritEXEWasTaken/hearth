// "Add to Hearth" links. A link only ever opens a page of this Hearth; nothing happens until
// the person confirms there. Unknown parameters are ignored, and every value is checked.

export type LinkTarget =
	| { kind: 'goto'; path: string; summary: string }
	| { kind: 'store_add'; url: string }
	| { kind: 'invalid'; reason: string };

const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
const SECTIONS = ['https'];

/** What a link asks for, as a page of this Hearth (or why it can't be followed). */
export function resolveLink(q: Pick<URLSearchParams, 'get'> & Iterable<[string, string]>): LinkTarget {
	const type = q.get('type') ?? '';
	if (type === 'install') {
		const entry = q.get('entry') ?? '';
		if (!NAME.test(entry)) return { kind: 'invalid', reason: 'The link names no valid store app.' };
		const out = new URLSearchParams();
		const addons = (q.get('addons') ?? '').split(',').filter((a) => NAME.test(a));
		if (addons.length) out.set('addons', addons.join(','));
		for (const [k, v] of q) {
			if (k.startsWith('opt.') && NAME.test(k.slice(4)) && v.length <= 128) out.set(k, v);
		}
		const qs = out.toString();
		return {
			kind: 'goto',
			path: `/store/${encodeURIComponent(entry)}${qs ? `?${qs}` : ''}`,
			summary: `Install ${entry} from the store`
		};
	}
	if (type === 'app') {
		const app = q.get('app') ?? '';
		if (!NAME.test(app)) return { kind: 'invalid', reason: 'The link names no valid app.' };
		return { kind: 'goto', path: `/apps/${encodeURIComponent(app)}`, summary: `Open ${app}` };
	}
	if (type === 'settings') {
		const section = q.get('section') ?? '';
		if (section && !SECTIONS.includes(section)) return { kind: 'invalid', reason: 'Unknown settings section.' };
		return {
			kind: 'goto',
			path: `/settings${section ? `#${section}` : ''}`,
			summary: section ? `Open Settings, ${section}` : 'Open Settings'
		};
	}
	if (type === 'store_add') {
		const url = q.get('url') ?? '';
		return /^https:\/\/[^\s/]+\S*$/.test(url) && url.length <= 512
			? { kind: 'store_add', url }
			: { kind: 'invalid', reason: 'The link has no valid https address for a store.' };
	}
	return { kind: 'invalid', reason: 'This kind of link is not known.' };
}
