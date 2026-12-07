import * as stylex from '@stylexjs/stylex'
import type { ProviderKind } from '@launcher/client'
import { colors } from '@/styles/tokens.stylex'

export const LAUNCHER_ICONS = {
  alert: 'li-alert',
  appearance: 'li-appearance',
  arrowDown: 'li-arrow-down',
  arrowLeft: 'li-arrow-left',
  arrowRight: 'li-arrow-right',
  arrowUp: 'li-arrow-up',
  arrowUpRight: 'li-arrow-up-right',
  bot: 'li-bot',
  caseSensitive: 'li-case-sensitive',
  changes: 'li-changes',
  chartColumn: 'li-chart-column',
  chartQuota: 'li-chart-quota',
  check: 'li-check',
  chevronDown: 'li-chevron-down',
  chevronRight: 'li-chevron-right',
  chevronUp: 'li-chevron-up',
  cloudUpload: 'li-cloud-upload',
  command: 'li-command',
  compose: 'li-compose',
  copy: 'li-copy',
  cornerDownRight: 'li-corner-down-right',
  download: 'li-download',
  ellipsis: 'li-ellipsis',
  externalLink: 'li-external-link',
  eye: 'li-eye',
  eyeOff: 'li-eye-off',
  file: 'li-file',
  fileDiff: 'li-file-diff',
  folder: 'li-folder',
  folderNew: 'li-folder-new',
  folderOpen: 'li-folder-open',
  fork: 'li-fork',
  gauge: 'li-gauge',
  gitBranch: 'li-git-branch',
  gitCommitHorizontal: 'li-git-commit-horizontal',
  github: 'li-github',
  globe: 'li-globe',
  hourglass: 'li-hourglass',
  info: 'li-info',
  laptop: 'li-laptop',
  list: 'li-list',
  listFilter: 'li-list-filter',
  loaderCircle: 'li-loader-circle',
  lock: 'li-lock',
  lockOpen: 'li-lock-open',
  panelLeft: 'li-panel-left',
  panelRight: 'li-panel-right',
  paperclip: 'li-paperclip',
  pencil: 'li-pencil',
  plus: 'li-plus',
  queue: 'li-queue',
  regex: 'li-regex',
  replace: 'li-replace',
  rewind: 'li-rewind',
  rotateCw: 'li-rotate-cw',
  search: 'li-search',
  server: 'li-server',
  settings: 'li-settings',
  slash: 'li-slash',
  sparkle: 'li-sparkle',
  star: 'li-star',
  starFilled: 'li-star-filled',
  stop: 'li-stop',
  stopFilled: 'li-stop-filled',
  target: 'li-target',
  terminal: 'li-terminal',
  terminalSquare: 'li-terminal-square',
  trash: 'li-trash',
  wholeWord: 'li-whole-word',
  wrench: 'li-wrench',
  x: 'li-x',
  zap: 'li-zap',
} as const

export type LauncherIconName = keyof typeof LAUNCHER_ICONS

const styles = stylex.create({
  root: {
    display: 'inline-grid',
    placeItems: 'center',
    flexShrink: 0,
    verticalAlign: 'middle',
  },
  xs: { width: 11, height: 11 },
  sm: { width: 13, height: 13 },
  md: { width: 15, height: 15 },
  lg: { width: 18, height: 18 },
  xl: { width: 20, height: 20 },
  spin: {
    animationName: 'launcher-spin',
    animationDuration: '900ms',
    animationTimingFunction: 'linear',
    animationIterationCount: 'infinite',
  },
  providerAmp: { color: '#f34e3f' },
  providerClaude: { color: '#d97757' },
  providerDeepSeek: { color: '#4d6bfe' },
  providerMono: { color: colors.text },
})

export type IconSize = 'xs' | 'sm' | 'md' | 'lg' | 'xl'

export function LauncherIcon({
  name,
  size = 'md',
  spin = false,
  label,
  xstyle,
}: {
  name: LauncherIconName
  size?: IconSize
  spin?: boolean
  label?: string
  xstyle?: stylex.StyleXStyles
}) {
  return (
    <span
      aria-hidden={label ? undefined : true}
      aria-label={label}
      role={label ? 'img' : undefined}
      {...stylex.props(styles.root, styles[size], spin && styles.spin, xstyle)}
    >
      <span aria-hidden="true" className={`launcher-icon-glyph ${LAUNCHER_ICONS[name]}`} />
    </span>
  )
}

const FILE_TYPE_ICONS = {
  angular: 'lift-angular',
  astro: 'lift-astro',
  audio: 'lift-audio',
  babel: 'lift-babel',
  biome: 'lift-biome',
  bun: 'lift-bun',
  c: 'lift-c',
  certificate: 'lift-certificate',
  clojure: 'lift-clojure',
  cmake: 'lift-cmake',
  coffee: 'lift-coffee',
  console: 'lift-console',
  cpp: 'lift-cpp',
  crystal: 'lift-crystal',
  csharp: 'lift-csharp',
  css: 'lift-css',
  dart: 'lift-dart',
  database: 'lift-database',
  deno: 'lift-deno',
  diff: 'lift-diff',
  docker: 'lift-docker',
  editorconfig: 'lift-editorconfig',
  elixir: 'lift-elixir',
  elm: 'lift-elm',
  erlang: 'lift-erlang',
  eslint: 'lift-eslint',
  exe: 'lift-exe',
  file: 'lift-file',
  firebase: 'lift-firebase',
  git: 'lift-git',
  gitlab: 'lift-gitlab',
  go: 'lift-go',
  gradle: 'lift-gradle',
  graphql: 'lift-graphql',
  haskell: 'lift-haskell',
  haxe: 'lift-haxe',
  helm: 'lift-helm',
  html: 'lift-html',
  image: 'lift-image',
  java: 'lift-java',
  javascript: 'lift-javascript',
  jinja: 'lift-jinja',
  json: 'lift-json',
  julia: 'lift-julia',
  kotlin: 'lift-kotlin',
  kubernetes: 'lift-kubernetes',
  lock: 'lift-lock',
  lua: 'lift-lua',
  makefile: 'lift-makefile',
  markdown: 'lift-markdown',
  nest: 'lift-nest',
  next: 'lift-next',
  nginx: 'lift-nginx',
  nix: 'lift-nix',
  nodejs: 'lift-nodejs',
  npm: 'lift-npm',
  nuxt: 'lift-nuxt',
  ocaml: 'lift-ocaml',
  pdf: 'lift-pdf',
  perl: 'lift-perl',
  php: 'lift-php',
  pnpm: 'lift-pnpm',
  powershell: 'lift-powershell',
  prettier: 'lift-prettier',
  prisma: 'lift-prisma',
  proto: 'lift-proto',
  pug: 'lift-pug',
  python: 'lift-python',
  react: 'lift-react',
  readme: 'lift-readme',
  rollup: 'lift-rollup',
  ruby: 'lift-ruby',
  rust: 'lift-rust',
  sass: 'lift-sass',
  scala: 'lift-scala',
  settings: 'lift-settings',
  solidity: 'lift-solidity',
  storybook: 'lift-storybook',
  stylelint: 'lift-stylelint',
  supabase: 'lift-supabase',
  svelte: 'lift-svelte',
  svg: 'lift-svg',
  swift: 'lift-swift',
  tailwindcss: 'lift-tailwindcss',
  terraform: 'lift-terraform',
  tex: 'lift-tex',
  turborepo: 'lift-turborepo',
  typescript: 'lift-typescript',
  video: 'lift-video',
  vite: 'lift-vite',
  vitest: 'lift-vitest',
  vue: 'lift-vue',
  webassembly: 'lift-webassembly',
  webpack: 'lift-webpack',
  xaml: 'lift-xaml',
  xml: 'lift-xml',
  yaml: 'lift-yaml',
  yarn: 'lift-yarn',
  zig: 'lift-zig',
  zip: 'lift-zip',
} as const

type FileTypeIconName = keyof typeof FILE_TYPE_ICONS

export function FileTypeIcon({
  path,
  size = 'sm',
  xstyle,
}: {
  path: string
  size?: IconSize
  xstyle?: stylex.StyleXStyles
}) {
  const name = fileTypeIconName(path)
  return (
    <span aria-hidden="true" {...stylex.props(styles.root, styles[size], xstyle)}>
      <span className={`launcher-icon-glyph ${FILE_TYPE_ICONS[name]}`} />
    </span>
  )
}

function fileTypeIconName(path: string): FileTypeIconName {
  const name = path.split(/[\\/]/).at(-1)?.toLocaleLowerCase() ?? path.toLocaleLowerCase()
  if (name.startsWith('readme')) return 'readme'
  if (/^(license|licence|copying)/.test(name)) return 'certificate'
  if (name.startsWith('dockerfile') || name.startsWith('compose.')) return 'docker'
  if (name === 'cmakelists.txt' || name.startsWith('cmake.')) return 'cmake'
  if (name === 'makefile' || name.startsWith('makefile.') || name === 'justfile') return 'makefile'
  if (['cargo.toml', 'cargo.lock', 'rust-toolchain.toml'].includes(name)) return 'rust'
  if (['go.mod', 'go.sum', 'go.work'].includes(name)) return 'go'
  if (name === 'pyproject.toml' || name === 'pipfile' || name.startsWith('requirements')) return 'python'
  if (['bun.lock', 'bun.lockb', 'bunfig.toml'].includes(name)) return 'bun'
  if (name.startsWith('pnpm-') || name === '.pnpmfile.cjs') return 'pnpm'
  if (name === 'yarn.lock' || name.startsWith('.yarnrc')) return 'yarn'
  if (name === 'package.json') return 'nodejs'
  if (name === 'package-lock.json') return 'npm'
  if (name === 'tsconfig.json' || name.startsWith('tsconfig.')) return 'typescript'
  if (name === 'jsconfig.json' || name.startsWith('jsconfig.')) return 'javascript'
  if (['.gitignore', '.gitattributes', '.gitmodules', '.gitconfig'].includes(name)) return 'git'
  if (name === '.editorconfig') return 'editorconfig'
  if (name.startsWith('.env')) return 'settings'
  if (name.startsWith('.prettier') || name.startsWith('prettier.config.')) return 'prettier'
  if (name.startsWith('.eslint') || name.startsWith('eslint.config.')) return 'eslint'
  if (name.startsWith('biome.json')) return 'biome'
  if (name.startsWith('.babel') || name.startsWith('babel.config.')) return 'babel'
  if (name.startsWith('.stylelint') || name.startsWith('stylelint.config.')) return 'stylelint'
  if (name.startsWith('vite.config.')) return 'vite'
  if (name.startsWith('vitest.config.') || name.startsWith('vitest.workspace.')) return 'vitest'
  if (name.startsWith('webpack.')) return 'webpack'
  if (name.startsWith('rollup.config.')) return 'rollup'
  if (name.startsWith('next.config.') || name === 'next-env.d.ts') return 'next'
  if (name.startsWith('nuxt.config.') || name === '.nuxtrc') return 'nuxt'
  if (name.startsWith('astro.config.')) return 'astro'
  if (name === 'angular.json' || name.endsWith('.component.ts')) return 'angular'
  if (name === 'nest-cli.json') return 'nest'
  if (name.startsWith('tailwind.config.')) return 'tailwindcss'
  if (name.startsWith('svelte.config.')) return 'svelte'
  if (name.startsWith('vue.config.')) return 'vue'
  if (name === 'firebase.json' || name === '.firebaserc') return 'firebase'
  if (name === 'supabase.toml') return 'supabase'
  if (name.startsWith('prisma.config.')) return 'prisma'
  if (name === 'turbo.json') return 'turborepo'
  if (name.startsWith('deno.json') || name === 'deno.lock') return 'deno'
  if (name === '.gitlab-ci.yml' || name === '.gitlab-ci.yaml') return 'gitlab'
  if (name === 'kustomization.yaml' || name === 'kustomization.yml') return 'kubernetes'
  if (name === 'chart.yaml' || name === 'values.yaml') return 'helm'
  if (name === 'nginx.conf') return 'nginx'
  if (name === '.nvmrc' || name === '.node-version') return 'nodejs'
  if (['build.gradle', 'settings.gradle', 'gradlew', 'gradlew.bat'].includes(name)) return 'gradle'
  if (name.includes('.stories.') || name.includes('.story.')) return 'storybook'
  if (name === 'gemfile' || name === 'gemfile.lock') return 'ruby'
  if (name === 'pom.xml') return 'java'

  const extension = name.includes('.') ? (name.split('.').at(-1) ?? '') : ''
  if (extension === 'rs') return 'rust'
  if (['js', 'mjs', 'cjs'].includes(extension)) return 'javascript'
  if (['ts', 'mts', 'cts'].includes(extension)) return 'typescript'
  if (['jsx', 'tsx'].includes(extension)) return 'react'
  if (['py', 'pyi', 'pyw'].includes(extension)) return 'python'
  if (extension === 'go') return 'go'
  if (['c', 'h', 'm'].includes(extension)) return 'c'
  if (['cc', 'cpp', 'cxx', 'hh', 'hpp', 'hxx', 'mm'].includes(extension)) return 'cpp'
  if (extension === 'cs') return 'csharp'
  if (extension === 'swift') return 'swift'
  if (['kt', 'kts'].includes(extension)) return 'kotlin'
  if (['java', 'class'].includes(extension)) return 'java'
  if (extension === 'rb') return 'ruby'
  if (extension === 'php') return 'php'
  if (['html', 'htm'].includes(extension)) return 'html'
  if (['css', 'less'].includes(extension)) return 'css'
  if (['scss', 'sass'].includes(extension)) return 'sass'
  if (['json', 'jsonc', 'jsonl'].includes(extension)) return 'json'
  if (['yaml', 'yml'].includes(extension)) return 'yaml'
  if (['toml', 'ini', 'cfg', 'conf', 'config'].includes(extension)) return 'settings'
  if (['xml', 'xsl', 'plist'].includes(extension)) return 'xml'
  if (['md', 'mdx', 'markdown'].includes(extension)) return 'markdown'
  if (['sh', 'bash', 'zsh', 'fish'].includes(extension)) return 'console'
  if (['ps1', 'psm1'].includes(extension)) return 'powershell'
  if (['sql', 'db', 'sqlite', 'sqlite3', 'csv', 'xls', 'xlsx'].includes(extension)) return 'database'
  if (['png', 'jpg', 'jpeg', 'gif', 'webp', 'avif', 'ico', 'tiff'].includes(extension)) return 'image'
  if (extension === 'svg') return 'svg'
  if (extension === 'pdf') return 'pdf'
  if (['mp3', 'wav', 'flac', 'ogg', 'm4a'].includes(extension)) return 'audio'
  if (['mp4', 'mov', 'avi', 'webm', 'mkv'].includes(extension)) return 'video'
  if (['zip', 'gz', 'tgz', 'bz2', 'xz', '7z', 'rar', 'tar', 'jar'].includes(extension)) return 'zip'
  if (['wasm', 'wat'].includes(extension)) return 'webassembly'
  if (
    ['svelte', 'vue', 'lua', 'dart', 'astro', 'prisma', 'xaml', 'zig', 'nix', 'proto'].includes(
      extension,
    )
  ) {
    return extension as FileTypeIconName
  }
  if (['tf', 'tfvars'].includes(extension)) return 'terraform'
  if (['graphql', 'gql'].includes(extension)) return 'graphql'
  if (['coffee', 'cson'].includes(extension)) return 'coffee'
  if (extension === 'cr') return 'crystal'
  if (['ex', 'exs'].includes(extension)) return 'elixir'
  if (extension === 'elm') return 'elm'
  if (['erl', 'hrl'].includes(extension)) return 'erlang'
  if (['clj', 'cljs', 'cljc', 'edn'].includes(extension)) return 'clojure'
  if (['hs', 'lhs'].includes(extension)) return 'haskell'
  if (['hx', 'hxml'].includes(extension)) return 'haxe'
  if (['jinja', 'jinja2', 'j2'].includes(extension)) return 'jinja'
  if (extension === 'jl') return 'julia'
  if (['ml', 'mli'].includes(extension)) return 'ocaml'
  if (['pl', 'pm'].includes(extension)) return 'perl'
  if (['pug', 'jade'].includes(extension)) return 'pug'
  if (['scala', 'sbt', 'sc'].includes(extension)) return 'scala'
  if (extension === 'sol') return 'solidity'
  if (['tex', 'sty', 'cls'].includes(extension)) return 'tex'
  if (['diff', 'patch'].includes(extension)) return 'diff'
  if (['exe', 'dll', 'so', 'dylib'].includes(extension)) return 'exe'
  if (extension === 'lock') return 'lock'
  return 'file'
}

const PROVIDER_ICONS: Record<ProviderKind, string> = {
  amp: 'li-provider-amp',
  antigravity: 'li-provider-antigravity',
  claude: 'li-provider-claude',
  codex: 'li-provider-openai',
  cursor: 'li-provider-cursor',
  deepSeek: 'li-provider-deepseek',
  fx: 'li-provider-fx',
  openCode: 'li-provider-opencode',
  grok: 'li-provider-grok',
  kimi: 'li-provider-kimi',
  ohMyPi: 'li-provider-ohmypi',
  pi: 'li-provider-pi',
}

export const PROVIDERS: Array<{
  id: ProviderKind
  name: string
  shortName: string
  command: string
}> = [
  { id: 'amp', name: 'Amp', shortName: 'Amp', command: 'amp' },
  { id: 'antigravity', name: 'Antigravity', shortName: 'Antigravity', command: 'agy' },
  { id: 'claude', name: 'Claude Code', shortName: 'Claude', command: 'claude' },
  { id: 'codex', name: 'Codex CLI', shortName: 'Codex', command: 'codex' },
  { id: 'cursor', name: 'Cursor CLI', shortName: 'Cursor', command: 'cursor-agent' },
  { id: 'deepSeek', name: 'DeepSeek Harness', shortName: 'DeepSeek', command: 'dsh' },
  { id: 'fx', name: 'Fx', shortName: 'Fx', command: 'fx' },
  { id: 'openCode', name: 'OpenCode', shortName: 'OpenCode', command: 'opencode' },
  { id: 'grok', name: 'Grok Build', shortName: 'Grok', command: 'grok' },
  { id: 'kimi', name: 'Kimi Code', shortName: 'Kimi', command: 'kimi' },
  { id: 'ohMyPi', name: 'Oh My Pi', shortName: 'Oh My Pi', command: 'omp' },
  { id: 'pi', name: 'Pi', shortName: 'Pi', command: 'pi' },
]

export function providerMeta(provider: ProviderKind) {
  return (
    PROVIDERS.find((candidate) => candidate.id === provider)
    ?? PROVIDERS.find((candidate) => candidate.id === 'codex')!
  )
}

export function ProviderIcon({
  provider,
  size = 'md',
  label,
  xstyle,
}: {
  provider: ProviderKind
  size?: IconSize
  label?: string
  xstyle?: stylex.StyleXStyles
}) {
  const tint =
    provider === 'amp'
      ? styles.providerAmp
      : provider === 'claude'
        ? styles.providerClaude
        : provider === 'deepSeek'
          ? styles.providerDeepSeek
          : styles.providerMono
  return (
    <span
      aria-hidden={label ? undefined : true}
      aria-label={label}
      role={label ? 'img' : undefined}
      {...stylex.props(styles.root, styles[size], tint, xstyle)}
    >
      <span aria-hidden="true" className={`launcher-icon-glyph ${PROVIDER_ICONS[provider]}`} />
    </span>
  )
}
