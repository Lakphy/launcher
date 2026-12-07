import * as stylex from '@stylexjs/stylex'

/**
 * Monochrome design tokens mapped 1:1 from native `src/theme.rs` & `src/ui/tokens.rs`.
 * Default values correspond to Light mode; `darkTheme` overrides with exact Dark values.
 */
export const colors = stylex.defineVars({
  canvas: '#FFFFFF',
  sidebar: '#FAFAFA',
  sidebarItemBg: 'rgba(10, 10, 10, 0.08)',
  sidebarItemHover: 'rgba(10, 10, 10, 0.04)',
  sidebarItemActive: 'rgba(10, 10, 10, 0.12)',

  surface: '#FFFFFF',
  raised: '#FFFFFF',
  composer: '#FFFFFF',
  bubble: '#F4F4F5',
  inset: '#FAFAFA',
  terminal: '#FFFFFF',

  overlay: 'rgba(10, 10, 10, 0.04)',
  overlayStrong: 'rgba(10, 10, 10, 0.08)',

  border: 'rgba(10, 10, 10, 0.09)',
  borderStrong: 'rgba(10, 10, 10, 0.15)',
  inputBorderFocus: 'rgba(10, 10, 10, 0.30)',

  text: '#0A0A0B',
  textSecondary: '#0A0A0B',
  textTertiary: '#52525B',
  textGhost: '#8A8A93',

  accent: '#0A0A0B',
  resizeHandle: '#52525B',
  gauge: '#18181B',

  selection: 'rgba(10, 10, 10, 0.14)',
  codeText: '#0A0A0B',
  codeWash: 'rgba(10, 10, 10, 0.06)',

  inverse: '#0A0A0B',
  onInverse: '#FFFFFF',

  warning: '#52525B',
  success: '#18181B',
  favorite: '#0A0A0B',
  danger: '#27272A',
  dangerSoft: 'rgba(10, 10, 10, 0.09)',

  scrimModal: 'rgba(0, 0, 0, 0.16)',
  scrimMedia: 'rgba(0, 0, 0, 0.82)',

  searchMatch: 'rgba(10, 10, 10, 0.10)',
  searchMatchActive: 'rgba(10, 10, 10, 0.24)',

  syntaxType: '#27272A',
  syntaxString: '#3F3F46',
  syntaxNumber: '#52525B',

  diffAddBg: 'rgba(24, 24, 27, 0.08)',
  diffAddGutter: 'rgba(24, 24, 27, 0.05)',
  diffDelBg: 'rgba(39, 39, 42, 0.10)',
  diffDelGutter: 'rgba(39, 39, 42, 0.06)',

  quotaSeries0: '#466bce',
  quotaSeries1: '#168579',
  quotaSeries2: '#b0682c',
  quotaSeries3: '#865dba',
  quotaSeries4: '#b44f77',
  quotaSeries5: '#277a9a',
})

export const radii = stylex.defineVars({
  xs: '4px',
  sm: '6px',
  md: '10px',
  lg: '14px',
  full: '9999px',
})

export const space = stylex.defineVars({
  xs: '4px',
  sm: '8px',
  md: '12px',
  lg: '16px',
  xl: '20px',
  xxl: '24px',
})

export const sizes = stylex.defineVars({
  windowInset: '4px',
  titlebar: '36px',
  toolbarBtn: '28px',
  controlXs: '20px',
  controlSm: '24px',
  controlMd: '28px',
  controlLg: '34px',
  rowCompact: '26px',
  rowStandard: '32px',
  iconXs: '11px',
  iconSm: '13px',
  iconMd: '15px',
  iconLg: '18px',
  contentMax: '720px',
})

/**
 * Chrome typography anchored at 14px root rem (`sp(x) = x / 14 rem`),
 * so changing the UI Font Size setting scales all chrome typography smoothly.
 */
export const fonts = stylex.defineVars({
  sans: "-apple-system, BlinkMacSystemFont, 'SF Pro Text', 'Inter', 'Segoe UI', system-ui, sans-serif",
  mono: "'JetBrains Mono', ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace",
  display: '2.1429rem',
  pageTitle: '1.4286rem',
  pageTitleLine: '1.8571rem',
  title: '1.1429rem',
  titleLine: '1.5714rem',
  headline: '1rem',
  headlineLine: '1.4286rem',
  body: '0.9286rem',
  bodyLine: '1.2857rem',
  subhead: '0.8571rem',
  subheadLine: '1.1429rem',
  caption: '0.7857rem',
  captionLine: '1rem',
  code: 'var(--launcher-code-font-size, 13px)',
})
