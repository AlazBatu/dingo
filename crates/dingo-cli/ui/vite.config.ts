import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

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
    lib: {
      entry: 'src/main.ts',
      name: 'DingoUI',
      formats: ['iife'],
      fileName: () => 'ui.js'
    }
  }
});
