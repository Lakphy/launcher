import { describe, expect, test } from 'vitest'
import { transcriptLinkRoute } from './transcript-links'

describe('transcriptLinkRoute', () => {
  test('preserves host paths and one-based file positions', () => {
    expect(transcriptLinkRoute('/work/src/app.rs:1596:8')).toEqual({
      kind: 'file', path: '/work/src/app.rs', location: { line: 1596, column: 8 },
    })
    expect(transcriptLinkRoute('file:///Users/egoist/My%20File.rs#L12C4')).toEqual({
      kind: 'file', path: '/Users/egoist/My File.rs', location: { line: 12, column: 4 },
    })
    expect(transcriptLinkRoute('../src/app.rs', 'docs')).toEqual({
      kind: 'file', path: '../src/app.rs', base: 'docs',
    })
  })

  test('does not pass a file or unknown scheme to the browser', () => {
    expect(transcriptLinkRoute('https://example.com/file.rs:12').kind).toBe('external')
    expect(transcriptLinkRoute('src/app.rs').kind).toBe('file')
    expect(transcriptLinkRoute('vscode://file/path').kind).toBe('blocked')
  })
})
