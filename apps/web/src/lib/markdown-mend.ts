/**
 * Closes hanging inline markers in a streaming markdown tail.
 * Direct TypeScript port of native `src/md/mend.rs` so streaming emphasis,
 * inline code, links, and setext underlines stay visually stable without reflow jitter.
 */

export const PENDING_LINK_URL = 'launcher:pending-link'
const ZERO_WIDTH_SPACE = '\u200B'

interface OpenDelimiter {
  marker: string
  owed: number
  openedAt: number
}

function isWhitespace(ch: string | undefined): boolean {
  return ch !== undefined && /\s/u.test(ch)
}

function isAlphanumeric(ch: string | undefined): boolean {
  return ch !== undefined && /[\p{L}\p{N}]/u.test(ch)
}

function isAsciiDigit(ch: string | undefined): boolean {
  return ch !== undefined && ch >= '0' && ch <= '9'
}

export function closeHangingMarkdown(text: string): string | null {
  if (!text) return null
  const chars = Array.from(text)
  const offsets: number[] = []
  let offset = 0
  for (const ch of chars) {
    offsets.push(offset)
    offset += ch.length
  }

  const at = (index: number): string | undefined => chars[index]
  const runLength = (start: number): number => {
    const marker = chars[start]
    let len = 1
    while (start + len < chars.length && chars[start + len] === marker) len += 1
    return len
  }

  const delimiters: OpenDelimiter[] = []
  const brackets: number[] = []
  let code: { run: number; contentAt: number } | null = null
  let lastContent: number | null = null
  let pendingUrl: number | null = null

  let index = 0
  while (index < chars.length) {
    const ch = chars[index]

    if (!code && ch === '\\') {
      if (index + 1 < chars.length) lastContent = index + 1
      index += 2
      continue
    }

    if (ch === '`') {
      const run = runLength(index)
      if (code) {
        if (run === code.run) {
          code = null
          lastContent = index + run - 1
        } else {
          lastContent = index + run - 1
        }
      } else {
        code = { run, contentAt: index + run }
      }
      index += run
      continue
    }

    if (code) {
      lastContent = index
      index += 1
      continue
    }

    if (ch === '$') {
      const run = Math.min(runLength(index), 2)
      let scan = index + run
      let closed = false
      while (scan < chars.length) {
        if (at(scan) === '\\') {
          scan += 2
          continue
        }
        if (at(scan) === '$' && runLength(scan) >= run) {
          index = scan + run
          lastContent = index - 1
          closed = true
          break
        }
        scan += 1
      }
      if (closed) continue
      const next = at(index + 1)
      if (run === 2 || (next !== undefined && !isWhitespace(next) && !isAsciiDigit(next))) {
        return null
      }
    }

    if (ch === '*' || ch === '_' || ch === '~') {
      const run = runLength(index)
      lastContent = scanDelimiter(delimiters, ch, run, index, lastContent, at)
      index += run
    } else if (ch === '[') {
      brackets.push(index)
      index += 1
    } else if (ch === ']') {
      const open = brackets.pop()
      if (open !== undefined) {
        for (let i = delimiters.length - 1; i >= 0; i--) {
          if (delimiters[i].openedAt >= open) delimiters.splice(i, 1)
        }
        if (at(index + 1) === '(') {
          let scan = index + 2
          let depth = 0
          while (true) {
            const c = at(scan)
            if (c === '(') {
              depth += 1
            } else if (c === ')') {
              if (depth === 0) break
              depth -= 1
            } else if (c === undefined) {
              pendingUrl = index
              break
            }
            scan += 1
          }
          if (pendingUrl !== null) break
          lastContent = scan
          index = scan + 1
          continue
        }
      }
      lastContent = index
      index += 1
    } else if (isWhitespace(ch)) {
      index += 1
    } else {
      lastContent = index
      index += 1
    }
  }

  const contentEnd =
    lastContent !== null ? offsets[lastContent] + chars[lastContent].length : text.length

  if (pendingUrl !== null) {
    const cut = offsets[pendingUrl]
    const closers = closeDelimiters(delimiters, lastContent, pendingUrl)
    const split = Math.min(contentEnd, cut)
    return `${text.slice(0, split)}${closers}${text.slice(split, cut)}](${PENDING_LINK_URL})`
  }

  let closers = ''
  if (code && lastContent !== null && lastContent >= code.contentAt) {
    closers += '`'.repeat(code.run)
  }
  closers += closeDelimiters(delimiters, lastContent, chars.length)
  const lastBracket = brackets.at(-1)
  if (lastBracket !== undefined && lastContent !== null && lastContent > lastBracket) {
    closers += `](${PENDING_LINK_URL})`
  }

  const setextGuard = needsSetextGuard(text)
  if (!closers && !setextGuard) return null

  return `${text.slice(0, contentEnd)}${closers}${text.slice(contentEnd)}${setextGuard ? ZERO_WIDTH_SPACE : ''}`
}

export function mendStreamingMarkdown(text: string): string {
  // Don't mend inside an open fenced code block; let the fence close naturally.
  const fenceMatches = text.match(/^ {0,3}(`{3,}|~{3,})/gm)
  if (fenceMatches && fenceMatches.length % 2 === 1) {
    return text
  }
  return closeHangingMarkdown(text) ?? text
}

function closeDelimiters(
  delimiters: OpenDelimiter[],
  lastContent: number | null,
  limit: number,
): string {
  let out = ''
  for (let i = delimiters.length - 1; i >= 0; i--) {
    const d = delimiters[i]
    if (d.openedAt >= limit) continue
    if (lastContent === null || lastContent < d.openedAt) continue
    out += d.marker.repeat(d.owed)
  }
  return out
}

function scanDelimiter(
  delimiters: OpenDelimiter[],
  marker: string,
  run: number,
  index: number,
  lastContent: number | null,
  at: (i: number) => string | undefined,
): number | null {
  if (marker === '~' && run < 2) {
    return index + run - 1
  }

  const before = index > 0 ? at(index - 1) : undefined
  const after = at(index + run)
  const canClose = before !== undefined && !isWhitespace(before)
  const canOpen = after !== undefined && !isWhitespace(after)

  if (canClose) {
    for (let i = delimiters.length - 1; i >= 0; i--) {
      if (delimiters[i].marker !== marker) continue
      if (lastContent !== null && lastContent >= delimiters[i].openedAt) {
        const owed = delimiters[i].owed
        if (run >= owed) {
          delimiters.length = i
        } else {
          delimiters[i].owed = owed - run
          delimiters.length = i + 1
        }
        return index + run - 1
      }
      break
    }
  }

  if (marker === '_' && isAlphanumeric(before)) {
    return index + run - 1
  }

  if (canOpen) {
    delimiters.push({ marker, owed: run, openedAt: index + run })
    return lastContent
  }

  return index + run - 1
}

function needsSetextGuard(text: string): boolean {
  if (text.endsWith('\n')) return false
  const lines = text.split('\n')
  const last = lines.at(-1)?.trimEnd()
  if (!last) return false
  let allDash = true
  let allEq = true
  for (const ch of last) {
    if (ch !== '-') allDash = false
    if (ch !== '=') allEq = false
  }
  if (!allDash && !allEq) return false
  const prev = lines.at(-2)?.trim()
  if (!prev) return false
  return !/^[-=#>`]/.test(prev)
}
