import { resolve } from 'node:path'
import babel from '@rolldown/plugin-babel'
import stylex from '@stylexjs/unplugin'
import viteReact, { reactCompilerPreset } from '@vitejs/plugin-react'
import { defineConfig, type Plugin } from 'vite'
import { launcherIconsPlugin } from './vite-plugins/launcher-icons.ts'

function stylexDevHtmlPlugin(): Plugin {
  return {
    name: 'launcher-stylex-dev-html',
    apply: 'serve',
    transformIndexHtml() {
      return [
        {
          tag: 'link',
          attrs: { rel: 'stylesheet', href: '/virtual:stylex.css' },
          injectTo: 'head',
        },
        {
          tag: 'script',
          attrs: { type: 'module', src: '/@id/virtual:stylex:runtime' },
          injectTo: 'body',
        },
      ]
    },
  }
}

export default defineConfig(({ command }) => ({
  server: {
    port: 3001,
  },
  resolve: {
    tsconfigPaths: true,
    dedupe: ['react', 'react-dom'],
  },
  optimizeDeps: {
    include: ['@pierre/diffs', '@pierre/diffs/edit', '@pierre/diffs/react'],
  },
  worker: {
    format: 'es',
  },
  build: {
    assetsDir: 'assets',
    target: 'es2022',
    sourcemap: false,
  },
  plugins: [
    launcherIconsPlugin(resolve(import.meta.dirname, '../../assets/icons')),
    stylex.vite({
      useCSSLayers: true,
      dev: command === 'serve',
      devMode: command === 'serve' ? 'full' : 'off',
      aliases: {
        '@/*': [resolve(import.meta.dirname, 'src/*')],
      },
      unstable_moduleResolution: {
        type: 'commonJS',
        rootDir: import.meta.dirname,
      },
    }),
    stylexDevHtmlPlugin(),
    viteReact(),
    babel({ presets: [reactCompilerPreset()] }),
  ],
}))
