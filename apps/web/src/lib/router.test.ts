import { describe, expect, it } from 'vitest'
import {
  formatAppRoute,
  isProviderSettingsPage,
  parseAppRoute,
  PROVIDER_KINDS,
  providerKindFromSettingsPage,
  providerSettingsPage,
} from './router'

describe('app router', () => {
  it('parses chat root and session query param', () => {
    expect(parseAppRoute('/', '')).toEqual({ kind: 'chat', sessionId: null })
    expect(parseAppRoute('/', '?session=abc-123')).toEqual({
      kind: 'chat',
      sessionId: 'abc-123',
    })
  })

  it('parses static and per-provider settings pages', () => {
    expect(parseAppRoute('/settings', '')).toEqual({
      kind: 'settings',
      page: 'general',
      sessionId: null,
    })
    expect(parseAppRoute('/settings/usage', '?session=s1')).toEqual({
      kind: 'settings',
      page: 'usage',
      sessionId: 's1',
    })
    expect(parseAppRoute('/settings/provider-claude', '')).toEqual({
      kind: 'settings',
      page: 'provider-claude',
      sessionId: null,
    })
    expect(parseAppRoute('/settings/unknown-page', '')).toEqual({
      kind: 'settings',
      page: 'general',
      sessionId: null,
    })
  })

  it('emits single-segment provider routes matching daemon web_ui.rs allowlist', () => {
    const safeSegment = /^[A-Za-z0-9_-][A-Za-z0-9._-]*$/
    for (const provider of PROVIDER_KINDS) {
      const page = providerSettingsPage(provider)
      expect(isProviderSettingsPage(page)).toBe(true)
      expect(providerKindFromSettingsPage(page)).toBe(provider)
      expect(safeSegment.test(page)).toBe(true)
      const href = formatAppRoute({ kind: 'settings', page, sessionId: 'sess-1' })
      expect(href).toBe(`/settings/${page}?session=sess-1`)
      expect(parseAppRoute(`/settings/${page}`, '?session=sess-1')).toEqual({
        kind: 'settings',
        page,
        sessionId: 'sess-1',
      })
    }
  })
})
