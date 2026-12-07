import * as stylex from '@stylexjs/stylex'
import { colors } from './tokens.stylex'

export const lightTheme = stylex.createTheme(colors, {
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

export const darkTheme = stylex.createTheme(colors, {
  canvas: '#161618',
  sidebar: '#161618',
  sidebarItemBg: 'rgba(255, 255, 255, 0.11)',
  sidebarItemHover: 'rgba(255, 255, 255, 0.055)',
  sidebarItemActive: 'rgba(255, 255, 255, 0.16)',

  surface: '#1B1B1E',
  raised: '#26262B',
  composer: '#222226',
  bubble: '#26262B',
  inset: '#141416',
  terminal: '#141416',

  overlay: 'rgba(255, 255, 255, 0.06)',
  overlayStrong: 'rgba(255, 255, 255, 0.11)',

  border: 'rgba(255, 255, 255, 0.08)',
  borderStrong: 'rgba(255, 255, 255, 0.15)',
  inputBorderFocus: 'rgba(255, 255, 255, 0.32)',

  text: '#ECECEE',
  textSecondary: '#ABABB2',
  textTertiary: '#8F8F98',
  textGhost: '#6C6C75',

  accent: '#F2F2F4',
  resizeHandle: '#A1A1AA',
  gauge: '#D4D4D8',

  selection: 'rgba(255, 255, 255, 0.20)',
  codeText: '#ECECEE',
  codeWash: 'rgba(255, 255, 255, 0.09)',

  inverse: '#F2F2F4',
  onInverse: '#141416',

  warning: '#A1A1AA',
  success: '#E4E4E7',
  favorite: '#F2F2F4',
  danger: '#D4D4D8',
  dangerSoft: 'rgba(255, 255, 255, 0.11)',

  scrimModal: 'rgba(0, 0, 0, 0.34)',
  scrimMedia: 'rgba(0, 0, 0, 0.82)',

  searchMatch: 'rgba(255, 255, 255, 0.14)',
  searchMatchActive: 'rgba(255, 255, 255, 0.30)',

  syntaxType: '#D4D4D8',
  syntaxString: '#B4B4BC',
  syntaxNumber: '#A1A1AA',

  diffAddBg: 'rgba(228, 228, 231, 0.14)',
  diffAddGutter: 'rgba(228, 228, 231, 0.10)',
  diffDelBg: 'rgba(212, 212, 216, 0.11)',
  diffDelGutter: 'rgba(212, 212, 216, 0.08)',

  quotaSeries0: '#86a6ff',
  quotaSeries1: '#50c9b4',
  quotaSeries2: '#ecae70',
  quotaSeries3: '#bd9bf2',
  quotaSeries4: '#ef92ad',
  quotaSeries5: '#71c3e8',
})

export const QUOTA_SERIES_DARK = [
  '#86a6ff',
  '#50c9b4',
  '#ecae70',
  '#bd9bf2',
  '#ef92ad',
  '#71c3e8',
] as const

export const QUOTA_SERIES_LIGHT = [
  '#466bce',
  '#168579',
  '#b0682c',
  '#865dba',
  '#b44f77',
  '#277a9a',
] as const
