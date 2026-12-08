import adapter from '@sveltejs/adapter-static';
import { sveltekit } from '@sveltejs/kit/vite';
import { defineConfig } from 'vite';

export default defineConfig({
	plugins: [sveltekit()],
	server: {
		// `npm run dev` against a running Hearth: HEARTH_URL=https://jarvis.example.ts.net npm run dev
		proxy: process.env.HEARTH_URL
			? {
					'/v1': { target: process.env.HEARTH_URL, changeOrigin: true, secure: false },
					'/ca.crt': { target: process.env.HEARTH_URL, changeOrigin: true, secure: false }
				}
			: undefined
	}
});
