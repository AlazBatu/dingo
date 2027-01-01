import { readFileSync } from 'node:fs';
import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// ui.js is built into the program, so the licence that Svelte asks to keep travels inside it.
const svelteLicence = readFileSync('node_modules/svelte/LICENSE.md', 'utf8').trim();

export default defineConfig({
  plugins: [
    svelte({
      compilerOptions: {
        fragments: 'tree'
      }
    })
  ],
  build: {
    outDir: '../src/web',
    emptyOutDir: false,
    sourcemap: false,
    rolldownOptions: {
      output: { postBanner: `/*! Contains Svelte.\n${svelteLicence}\n*/` }
    },
    lib: {
      entry: 'src/main.ts',
      name: 'DingoUI',
      formats: ['iife'],
      fileName: () => 'ui.js'
    }
  }
});
