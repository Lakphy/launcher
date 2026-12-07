import { describe, expect, it } from 'vitest'
import { closeHangingMarkdown, PENDING_LINK_URL } from './markdown-mend'

describe('closeHangingMarkdown', () => {
  it('returns null for already-closed markdown', () => {
    expect(closeHangingMarkdown('')).toBeNull()
    expect(closeHangingMarkdown('Hello **world** and `code`.')).toBeNull()
  })

  it('closes hanging bold, italic, and inline code during streaming', () => {
    expect(closeHangingMarkdown('Hello **streaming')).toBe('Hello **streaming**')
    expect(closeHangingMarkdown('Hello *italic')).toBe('Hello *italic*')
    expect(closeHangingMarkdown('Run `cargo check')).toBe('Run `cargo check`')
  })

  it('completes hanging link URLs with pending sentinel', () => {
    const mended = closeHangingMarkdown('See [docs](https://example')
    expect(mended).not.toBeNull()
    expect(mended).toContain(PENDING_LINK_URL)
  })

  it('guards trailing setext underline against heading flash', () => {
    const mended = closeHangingMarkdown('Paragraph line\n---')
    expect(mended).not.toBeNull()
    expect(mended?.endsWith('\u200B')).toBe(true)
  })
})
