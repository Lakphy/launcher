import { resolve } from 'node:path'
import { readFile } from 'node:fs/promises'
import { describe, expect, test } from 'vitest'
import { parseRustI18nCatalog } from './i18n-core'
import { fuzzyScore, shouldKeepPreviousPaletteItems } from './palette-search'

describe('command palette search parity', () => {
  test('ranks contiguous matches above word initials and word initials above loose matches', () => {
    const contiguous = fuzzyScore('da', 'launcher-daemon')
    const initials = fuzzyScore('da', 'Debug agent')
    const loose = fuzzyScore('da', 'Details')

    expect(contiguous).toBeGreaterThan(initials!)
    expect(initials).toBeGreaterThan(loose!)
    expect(fuzzyScore('missing', 'launcher-daemon')).toBeNull()
  })

  test('finds the daemon settings by executable name in every supported language', async () => {
    for (const [locale, file] of [['en', 'app.yml'], ['zh-CN', 'zh-CN.yml'], ['ja', 'ja.yml']] as const) {
      const catalog = await readFile(resolve(process.cwd(), '../../locales', file), 'utf8')
      const messages = parseRustI18nCatalog(catalog, locale)
      expect(messages['settings.daemon']).toBe('launcher-daemon')
      expect(messages['settings.daemon_keywords']).toContain('launcher-daemon')
    }
  })

  test('keeps useful rows during a pending transcript search', () => {
    expect(shouldKeepPreviousPaletteItems(0, true, 4)).toBe(true)
    expect(shouldKeepPreviousPaletteItems(1, true, 4)).toBe(false)
    expect(shouldKeepPreviousPaletteItems(0, false, 4)).toBe(false)
  })
})
