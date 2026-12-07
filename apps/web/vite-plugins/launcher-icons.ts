import { readdirSync, readFileSync } from 'node:fs'
import { basename, join, resolve } from 'node:path'
import type { Plugin } from 'vite'

const VIRTUAL_ID = 'virtual:launcher-icons.css'
const RESOLVED_ID = `\0${VIRTUAL_ID}`

function toDataUri(svg: string): string {
  const cleaned = svg
    .replace(/<\?xml[\s\S]*?\?>/g, '')
    .replace(/<!--[\s\S]*?-->/g, '')
    .replace(/#000000\b|#000\b/gi, 'currentColor')
    .replace(/\s+/g, ' ')
    .trim()
  return `url("data:image/svg+xml,${encodeURIComponent(cleaned)}")`
}

function collectSvgClasses(dir: string, prefix: string): string[] {
  const rules: string[] = []
  let entries: string[]
  try {
    entries = readdirSync(dir)
      .filter((name) => name.endsWith('.svg'))
      .sort()
  } catch {
    return rules
  }
  for (const file of entries) {
    const name = basename(file, '.svg')
    const svg = readFileSync(join(dir, file), 'utf8')
    const uri = toDataUri(svg)
    rules.push(`.${prefix}${name}{--li-svg:${uri};}`)
  }
  return rules
}

export function launcherIconsPlugin(iconsRoot: string): Plugin {
  const rootDir = resolve(iconsRoot)
  const fileTypesDir = join(rootDir, 'file-types')

  function buildCss(): string {
    const base =
      '.launcher-icon-glyph{display:inline-block;width:100%;height:100%;background-color:currentColor;-webkit-mask-image:var(--li-svg);mask-image:var(--li-svg);-webkit-mask-repeat:no-repeat;mask-repeat:no-repeat;-webkit-mask-position:center;mask-position:center;-webkit-mask-size:contain;mask-size:contain;}'
    const mainRules = collectSvgClasses(rootDir, 'li-')
    const fileRules = collectSvgClasses(fileTypesDir, 'lift-')
    return [base, ...mainRules, ...fileRules].join('\n')
  }

  return {
    name: 'launcher-icons',
    resolveId(id) {
      if (id === VIRTUAL_ID) return RESOLVED_ID
      return null
    },
    load(id) {
      if (id === RESOLVED_ID) return buildCss()
      return null
    },
  }
}
