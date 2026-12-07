const MAX_CACHE_ENTRIES = 256
const MAX_FORMULA_LENGTH = 8192

type KatexModule = typeof import('katex')

let katexPromise: Promise<KatexModule> | null = null
let katexLoaded: KatexModule | null = null
const htmlCache = new Map<string, string | null>()

export function loadKatex(): Promise<KatexModule> {
  if (!katexPromise) {
    katexPromise = Promise.all([import('katex'), import('katex/dist/katex.min.css')]).then(
      ([mod]) => {
        katexLoaded = mod
        return mod
      },
    )
  }
  return katexPromise
}

export function renderMathSync(expression: string, displayMode: boolean): string | null | undefined {
  if (expression.length > MAX_FORMULA_LENGTH) return null
  const key = `${displayMode ? 'D' : 'I'}:${expression}`
  if (htmlCache.has(key)) {
    const hit = htmlCache.get(key)
    htmlCache.delete(key)
    htmlCache.set(key, hit ?? null)
    return hit
  }
  if (!katexLoaded) return undefined
  return computeHtml(katexLoaded, key, expression, displayMode)
}

export async function renderMathAsync(expression: string, displayMode: boolean): Promise<string | null> {
  if (expression.length > MAX_FORMULA_LENGTH) return null
  const key = `${displayMode ? 'D' : 'I'}:${expression}`
  if (htmlCache.has(key)) return htmlCache.get(key) ?? null
  const mod = await loadKatex()
  return computeHtml(mod, key, expression, displayMode)
}

function computeHtml(
  mod: KatexModule,
  key: string,
  expression: string,
  displayMode: boolean,
): string | null {
  try {
    const html = mod.default.renderToString(expression, {
      displayMode,
      throwOnError: true,
      strict: 'ignore',
      trust: false,
      output: 'htmlAndMathml',
    })
    cachePut(key, html)
    return html
  } catch {
    cachePut(key, null)
    return null
  }
}

function cachePut(key: string, value: string | null) {
  if (htmlCache.size >= MAX_CACHE_ENTRIES) {
    const oldest = htmlCache.keys().next().value
    if (oldest !== undefined) htmlCache.delete(oldest)
  }
  htmlCache.set(key, value)
}

export interface MathSegment {
  type: 'text' | 'inline-math' | 'display-math'
  value: string
}

/**
 * Splits a text run into plain text and LaTeX math segments (`$...$` and `$$...$$`).
 * Respects escaped `\$` and avoids treating currency like `$5` as math.
 */
export function splitMathSegments(text: string): MathSegment[] | null {
  if (!text.includes('$')) return null
  const segments: MathSegment[] = []
  let i = 0
  let plainStart = 0
  let foundMath = false

  while (i < text.length) {
    if (text[i] === '\\' && text[i + 1] === '$') {
      i += 2
      continue
    }
    if (text[i] !== '$') {
      i += 1
      continue
    }

    const isDisplay = text[i + 1] === '$'
    const delimLen = isDisplay ? 2 : 1
    const contentStart = i + delimLen

    // Inline math cannot start with whitespace or a bare digit (currency like `$100 and $200`).
    if (!isDisplay) {
      const first = text[contentStart]
      if (!first || /\s/.test(first)) {
        i += 1
        continue
      }
    }

    let scan = contentStart
    let closeIndex = -1
    while (scan < text.length) {
      if (text[scan] === '\\') {
        scan += 2
        continue
      }
      if (isDisplay) {
        if (text[scan] === '$' && text[scan + 1] === '$') {
          closeIndex = scan
          break
        }
      } else {
        if (text[scan] === '\n') break
        if (text[scan] === '$' && text[scan - 1] !== ' ') {
          const next = text[scan + 1]
          // Don't treat `$5 to $10` where closing `$` is immediately followed by a digit.
          if (next && /[0-9]/.test(next)) {
            scan += 1
            continue
          }
          closeIndex = scan
          break
        }
      }
      scan += 1
    }

    if (closeIndex === -1 || closeIndex === contentStart) {
      i += delimLen
      continue
    }

    const expr = text.slice(contentStart, closeIndex).trim()
    if (!expr) {
      i = closeIndex + delimLen
      continue
    }

    if (i > plainStart) {
      segments.push({ type: 'text', value: text.slice(plainStart, i) })
    }
    segments.push({
      type: isDisplay ? 'display-math' : 'inline-math',
      value: expr,
    })
    foundMath = true
    i = closeIndex + delimLen
    plainStart = i
  }

  if (!foundMath) return null
  if (plainStart < text.length) {
    segments.push({ type: 'text', value: text.slice(plainStart) })
  }
  return segments
}
