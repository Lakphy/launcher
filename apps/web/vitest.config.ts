import { defineConfig } from 'vitest/config'

export default defineConfig({
  resolve: {
    tsconfigPaths: true,
    dedupe: ['react', 'react-dom'],
  },
  test: {
    // React Query and Diffs are hoisted alongside Expo's React. Let Vite resolve their
    // hooks against the same React instance as the web renderer.
    server: { deps: { inline: ['@tanstack/react-query', '@pierre/diffs'] } },
    environment: 'happy-dom',
    include: ['src/**/*.test.{ts,tsx}'],
    globals: false,
  },
})
