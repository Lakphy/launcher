import { describe, expect, it } from 'vitest'
import { splitMathSegments } from './math-render'

describe('splitMathSegments', () => {
  it('splits inline and display LaTeX expressions', () => {
    expect(splitMathSegments('Energy is $E = mc^2$ and $$a^2 + b^2 = c^2$$.')).toEqual([
      { type: 'text', value: 'Energy is ' },
      { type: 'inline-math', value: 'E = mc^2' },
      { type: 'text', value: ' and ' },
      { type: 'display-math', value: 'a^2 + b^2 = c^2' },
      { type: 'text', value: '.' },
    ])
  })

  it('does not treat currency values or escaped dollars as math', () => {
    expect(splitMathSegments('Costs $5 or $10 total.')).toBeNull()
    expect(splitMathSegments('Literal \\$x\\$ stays plain.')).toBeNull()
  })
})
