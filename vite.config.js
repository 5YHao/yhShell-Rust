import { defineConfig } from 'vite';

export default defineConfig({
  root: 'web',
  clearScreen: false,
  server: {
    host: 'localhost',
    port: 1420,
    strictPort: true,
    watch: { ignored: ['**/target/**', '**/.tools/**'] },
  },
});
