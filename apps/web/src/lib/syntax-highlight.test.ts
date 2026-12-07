import { describe, expect, it } from 'vitest'
import { highlightCodeLines } from './syntax-highlight'

describe('highlightCodeLines', () => {
  it('tokenizes Rust keywords, types, functions, strings, and comments', () => {
    const code = 'pub fn greet(name: String) -> usize {\n  // hello\n  let msg = "hi";\n  42\n}'
    const lines = highlightCodeLines(code, 'rust')
    expect(lines).toHaveLength(5)
    expect(lines[0].some((t) => t.kind === 'keyword')).toBe(true)
    expect(lines[0].some((t) => t.kind === 'function')).toBe(true)
    expect(lines[0].some((t) => t.kind === 'type')).toBe(true)
    expect(lines[1].some((t) => t.kind === 'comment')).toBe(true)
    expect(lines[2].some((t) => t.kind === 'string')).toBe(true)
    expect(lines[3].some((t) => t.kind === 'number')).toBe(true)
  })

  it('highlights unified diff additions, removals, and hunk headers', () => {
    const patch = '@@ -1,2 +1,2 @@\n-old line\n+new line\n unchanged'
    const lines = highlightCodeLines(patch, 'diff')
    expect(lines[0][0]?.kind).toBe('meta')
    expect(lines[1][0]?.kind).toBe('removed')
    expect(lines[2][0]?.kind).toBe('added')
    expect(lines[3]).toEqual([])
  })

  it('returns empty token lists for unknown languages', () => {
    const lines = highlightCodeLines('plain text\nsecond line', 'unknown-lang')
    expect(lines).toEqual([[], []])
  })
})
