import { readdirSync, readFileSync, statSync } from 'node:fs'
import { join, resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import {
  backgroundStatusKey,
  goalChipKey,
  goalStatusKey,
  translate,
  type AppLocale,
} from './i18n'

const LOCALES: AppLocale[] = ['en', 'zh-CN', 'ja']

function collectSourceFiles(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry)
    if (statSync(full).isDirectory()) {
      if (entry === 'generated') continue
      collectSourceFiles(full, out)
    } else if (
      (full.endsWith('.ts') || full.endsWith('.tsx')) &&
      !full.endsWith('.test.ts') &&
      !full.endsWith('.test.tsx')
    ) {
      out.push(full)
    }
  }
  return out
}

interface ExtractedCall {
  name: string
  line: number
  args: string[]
}

function extractTranslationCalls(src: string): ExtractedCall[] {
  const results: ExtractedCall[] = []
  const re = /(?<![A-Za-z0-9_$.])(t|translate)(?:\?\.)?\s*\(/g
  let m: RegExpExecArray | null
  while ((m = re.exec(src))) {
    const start = m.index
    const before = src.slice(Math.max(0, start - 24), start)
    if (/\b(?:function|const|let|var)\s+$/.test(before)) continue
    let i = m.index + m[0].length
    let depth = 1
    let argStart = i
    const args: string[] = []
    let inStr: string | null = null
    while (i < src.length && depth > 0) {
      const ch = src[i]!
      if (inStr) {
        if (ch === '\\') {
          i += 2
          continue
        }
        if (ch === inStr) inStr = null
      } else {
        if (ch === "'" || ch === '"' || ch === '`') inStr = ch
        else if (ch === '(' || ch === '{' || ch === '[') depth += 1
        else if (ch === ')' || ch === '}' || ch === ']') {
          depth -= 1
          if (depth === 0) {
            args.push(src.slice(argStart, i).trim())
            break
          }
        } else if (ch === ',' && depth === 1) {
          args.push(src.slice(argStart, i).trim())
          argStart = i + 1
        }
      }
      i += 1
    }
    const line = src.slice(0, start).split('\n').length
    results.push({ name: m[1]!, line, args })
  }
  return results
}

function parseObjectKeys(objExpr: string): string[] | null {
  const s = objExpr.trim()
  if (!s.startsWith('{') || !s.endsWith('}')) return null
  const inner = s.slice(1, -1)
  const keys: string[] = []
  let depth = 0
  let inStr: string | null = null
  let start = 0
  const parts: string[] = []
  for (let i = 0; i < inner.length; i += 1) {
    const ch = inner[i]!
    if (inStr) {
      if (ch === '\\') {
        i += 1
        continue
      }
      if (ch === inStr) inStr = null
    } else {
      if (ch === "'" || ch === '"' || ch === '`') inStr = ch
      else if (ch === '(' || ch === '{' || ch === '[') depth += 1
      else if (ch === ')' || ch === '}' || ch === ']') depth -= 1
      else if (ch === ',' && depth === 0) {
        parts.push(inner.slice(start, i).trim())
        start = i + 1
      }
    }
  }
  const last = inner.slice(start).trim()
  if (last) parts.push(last)
  for (const p of parts) {
    if (!p) continue
    if (p.startsWith('...')) return null
    const km = p.match(/^['"]?([A-Za-z0-9_]+)['"]?\s*(?::|$)/)
    if (km) keys.push(km[1]!)
  }
  return keys
}

function allSourceFiles() {
  const webSrc = resolve(process.cwd(), 'src')
  const clientSrc = resolve(process.cwd(), '../../packages/launcher-client/src')
  return [...collectSourceFiles(webSrc), ...collectSourceFiles(clientSrc)]
}

describe('web i18n key coverage', () => {
  it('resolves every t(), t?.(), translate(), ternary, and lookup-table key in en, zh-CN, and ja', () => {
    const keys = new Set<string>()
    const templateLiteralCalls: string[] = []

    for (const file of allSourceFiles()) {
      const source = readFileSync(file, 'utf8')
      for (const call of extractTranslationCalls(source)) {
        const keyIdx = call.name === 'translate' ? 1 : 0
        const keyExpr = call.args[keyIdx]
        if (!keyExpr || keyExpr.includes(': string') || keyExpr.includes(': AppLocale')) continue
        if (keyExpr.startsWith('`') && keyExpr.includes('${')) {
          templateLiteralCalls.push(`${file}:${call.line}: ${keyExpr}`)
          continue
        }
        // Extract all quoted dotted string literals inside the key expression (handles direct literals, ternaries, and inline maps).
        for (const match of keyExpr.matchAll(/['"]([a-z][a-z0-9_]*\.[a-z0-9_.-]+)['"]/g)) {
          keys.add(match[1]!)
        }
      }
      // Also capture keys stored in lookup tables (*Key / label / description / return 'prefix.key')
      for (const match of source.matchAll(
        /(?:labelKey|descKey|label|description)\s*:\s*['"]([a-z][a-z0-9_]*\.[a-z0-9_.-]+)['"]/g,
      )) {
        keys.add(match[1]!)
      }
      for (const match of source.matchAll(
        /\breturn\s+['"]((?:quota|sidebar|mode|goal|background|activity|duration|transcript|usage|diff|agent_preset)\.[a-z0-9_.-]+)['"]/g,
      )) {
        keys.add(match[1]!)
      }
    }

    // Exercise status key helpers exhaustively
    for (const s of [
      'starting',
      'running',
      'monitoring',
      'stopping',
      'completed',
      'failed',
      'stopped',
      'lost',
    ] as const) {
      keys.add(backgroundStatusKey(s))
    }
    for (const s of [
      'active',
      'paused',
      'blocked',
      'usageLimited',
      'budgetLimited',
      'complete',
    ] as const) {
      keys.add(goalStatusKey(s))
      keys.add(goalChipKey(s))
    }

    expect(templateLiteralCalls).toEqual([])
    expect(keys.size).toBeGreaterThan(150)

    const missing: string[] = []
    for (const locale of LOCALES) {
      for (const key of keys) {
        if (translate(locale, key) === key) {
          missing.push(`${locale}:${key}`)
        }
      }
    }
    expect(missing).toEqual([])
  })

  it('passes matching %{var} interpolation arguments for every t() call across en, zh-CN, and ja', () => {
    const mismatches: string[] = []
    for (const file of allSourceFiles()) {
      const source = readFileSync(file, 'utf8')
      for (const call of extractTranslationCalls(source)) {
        const keyIdx = call.name === 'translate' ? 1 : 0
        const keyExpr = call.args[keyIdx]
        const paramsExpr = call.args[keyIdx + 1]
        if (!keyExpr) continue
        const lit = keyExpr.match(/^['"]([A-Za-z0-9_.-]+)['"]$/)
        if (!lit) continue
        const key = lit[1]!
        const passedVars = paramsExpr ? parseObjectKeys(paramsExpr) : []
        if (passedVars === null) continue

        for (const locale of LOCALES) {
          const rendered = translate(locale, key)
          const expectedVars = [...rendered.matchAll(/%\{([^}]+)\}/g)].map((m) => m[1]!)
          const missing = expectedVars.filter((v) => !passedVars.includes(v))
          const unused = passedVars.filter((v) => !expectedVars.includes(v))
          if (missing.length > 0) {
            mismatches.push(
              `${file}:${call.line} [${locale}] t('${key}') missing [${missing.join(', ')}]`,
            )
          }
          if (unused.length > 0) {
            mismatches.push(
              `${file}:${call.line} [${locale}] t('${key}') unused params [${unused.join(', ')}]`,
            )
          }
        }
      }
    }
    expect(mismatches).toEqual([])
  })
})
