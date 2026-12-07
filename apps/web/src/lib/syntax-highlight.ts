/**
 * Paint-only single-pass monochrome syntax lexer ported from `src/md/highlight.rs`.
 * Zero dependencies, sub-millisecond even during streaming, and identical monochrome
 * token classes to the native GPUI client.
 */

export type TokenClass =
  | 'keyword'
  | 'literal'
  | 'string'
  | 'comment'
  | 'number'
  | 'type'
  | 'function'
  | 'meta'
  | 'added'
  | 'removed'

export interface HighlightToken {
  start: number
  end: number
  kind: TokenClass
}

interface LangSpec {
  keywords: Set<string>
  literals: Set<string>
  lineComment?: string
  blockCommentStart?: string
  blockCommentEnd?: string
  hashComment?: boolean
  dashComment?: boolean
  metaPrefix?: boolean
  isDiff?: boolean
  isJson?: boolean
}

const SCRIPT_KEYWORDS = new Set([
  'as', 'async', 'await', 'break', 'case', 'catch', 'class', 'const', 'continue',
  'debugger', 'declare', 'default', 'delete', 'do', 'else', 'enum', 'export',
  'extends', 'finally', 'for', 'from', 'function', 'get', 'if', 'implements',
  'import', 'in', 'infer', 'instanceof', 'interface', 'is', 'keyof', 'let',
  'module', 'namespace', 'new', 'of', 'override', 'package', 'private',
  'protected', 'public', 'readonly', 'return', 'satisfies', 'set', 'static',
  'super', 'switch', 'this', 'throw', 'try', 'type', 'typeof', 'var', 'void',
  'while', 'with', 'yield',
])

const RUST_KEYWORDS = new Set([
  'as', 'async', 'await', 'break', 'const', 'continue', 'crate', 'dyn', 'else',
  'enum', 'extern', 'fn', 'for', 'if', 'impl', 'in', 'let', 'loop', 'match',
  'mod', 'move', 'mut', 'pub', 'ref', 'return', 'self', 'Self', 'static',
  'struct', 'super', 'trait', 'type', 'unsafe', 'use', 'where', 'while',
])

const PYTHON_KEYWORDS = new Set([
  'and', 'as', 'assert', 'async', 'await', 'break', 'case', 'class', 'continue',
  'def', 'del', 'elif', 'else', 'except', 'finally', 'for', 'from', 'global',
  'if', 'import', 'in', 'is', 'lambda', 'match', 'nonlocal', 'not', 'or',
  'pass', 'raise', 'return', 'try', 'while', 'with', 'yield',
])

const GO_KEYWORDS = new Set([
  'break', 'case', 'chan', 'const', 'continue', 'default', 'defer', 'else',
  'fallthrough', 'for', 'func', 'go', 'goto', 'if', 'import', 'interface',
  'map', 'package', 'range', 'return', 'select', 'struct', 'switch', 'type',
  'var',
])

const C_KEYWORDS = new Set([
  'auto', 'break', 'case', 'char', 'class', 'const', 'constexpr', 'continue',
  'default', 'delete', 'do', 'double', 'else', 'enum', 'explicit', 'extern',
  'float', 'for', 'friend', 'goto', 'if', 'inline', 'int', 'long', 'namespace',
  'new', 'noexcept', 'operator', 'override', 'private', 'protected', 'public',
  'register', 'return', 'short', 'signed', 'sizeof', 'static', 'struct',
  'switch', 'template', 'this', 'throw', 'try', 'typedef', 'typename', 'union',
  'unsigned', 'using', 'virtual', 'void', 'volatile', 'while',
])

const SHELL_KEYWORDS = new Set([
  'case', 'do', 'done', 'elif', 'else', 'esac', 'export', 'fi', 'for',
  'function', 'if', 'in', 'local', 'readonly', 'return', 'select', 'set',
  'shift', 'then', 'until', 'while', 'FROM', 'RUN', 'CMD', 'COPY', 'ADD',
  'ENV', 'WORKDIR', 'EXPOSE', 'ENTRYPOINT', 'ARG',
])

const SQL_KEYWORDS = new Set([
  'SELECT', 'FROM', 'WHERE', 'JOIN', 'LEFT', 'RIGHT', 'INNER', 'OUTER', 'ON',
  'GROUP', 'BY', 'ORDER', 'ASC', 'DESC', 'LIMIT', 'OFFSET', 'INSERT', 'INTO',
  'VALUES', 'UPDATE', 'SET', 'DELETE', 'CREATE', 'TABLE', 'INDEX', 'ALTER',
  'DROP', 'AND', 'OR', 'NOT', 'IN', 'IS', 'AS', 'DISTINCT', 'HAVING', 'UNION',
  'select', 'from', 'where', 'join', 'left', 'right', 'inner', 'outer', 'on',
  'group', 'by', 'order', 'asc', 'desc', 'limit', 'offset', 'insert', 'into',
  'values', 'update', 'set', 'delete', 'create', 'table', 'index', 'alter',
  'drop', 'and', 'or', 'not', 'in', 'is', 'as', 'distinct', 'having', 'union',
])

const COMMON_LITERALS = new Set([
  'true', 'false', 'null', 'undefined', 'nil', 'None', 'True', 'False',
  'NaN', 'Infinity', 'Some', 'Ok', 'Err', 'NULL',
])

const SPECS: Record<string, LangSpec> = {
  script: {
    keywords: SCRIPT_KEYWORDS,
    literals: COMMON_LITERALS,
    lineComment: '//',
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
    metaPrefix: true,
  },
  rust: {
    keywords: RUST_KEYWORDS,
    literals: COMMON_LITERALS,
    lineComment: '//',
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
    metaPrefix: true,
  },
  python: {
    keywords: PYTHON_KEYWORDS,
    literals: COMMON_LITERALS,
    hashComment: true,
    metaPrefix: true,
  },
  go: {
    keywords: GO_KEYWORDS,
    literals: COMMON_LITERALS,
    lineComment: '//',
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
  },
  c: {
    keywords: C_KEYWORDS,
    literals: COMMON_LITERALS,
    lineComment: '//',
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
    metaPrefix: true,
  },
  shell: {
    keywords: SHELL_KEYWORDS,
    literals: COMMON_LITERALS,
    hashComment: true,
    metaPrefix: true,
  },
  sql: {
    keywords: SQL_KEYWORDS,
    literals: COMMON_LITERALS,
    dashComment: true,
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
  },
  json: {
    keywords: new Set(),
    literals: COMMON_LITERALS,
    lineComment: '//',
    isJson: true,
  },
  yaml: {
    keywords: new Set(),
    literals: COMMON_LITERALS,
    hashComment: true,
  },
  css: {
    keywords: new Set(['@import', '@media', '@layer', '@keyframes', '@supports', 'from', 'to']),
    literals: COMMON_LITERALS,
    blockCommentStart: '/*',
    blockCommentEnd: '*/',
    metaPrefix: true,
  },
  diff: {
    keywords: new Set(),
    literals: new Set(),
    isDiff: true,
  },
}

export function resolveHighlightLang(tag?: string | null): string | null {
  const clean = (tag ?? '').trim().toLowerCase()
  switch (clean) {
    case 'rust':
    case 'rs':
      return 'rust'
    case 'js':
    case 'jsx':
    case 'mjs':
    case 'cjs':
    case 'javascript':
    case 'ts':
    case 'tsx':
    case 'mts':
    case 'cts':
    case 'typescript':
      return 'script'
    case 'py':
    case 'python':
    case 'python3':
      return 'python'
    case 'go':
    case 'golang':
      return 'go'
    case 'c':
    case 'h':
    case 'cc':
    case 'cpp':
    case 'c++':
    case 'cxx':
    case 'hpp':
    case 'java':
    case 'kt':
    case 'kotlin':
    case 'swift':
    case 'cs':
    case 'csharp':
      return 'c'
    case 'sh':
    case 'bash':
    case 'zsh':
    case 'shell':
    case 'fish':
    case 'dockerfile':
    case 'docker':
    case 'makefile':
    case 'rb':
    case 'ruby':
      return 'shell'
    case 'sql':
    case 'postgres':
    case 'sqlite':
    case 'mysql':
      return 'sql'
    case 'json':
    case 'jsonc':
    case 'json5':
      return 'json'
    case 'yaml':
    case 'yml':
    case 'toml':
    case 'ini':
      return 'yaml'
    case 'css':
    case 'scss':
    case 'sass':
    case 'less':
      return 'css'
    case 'diff':
    case 'patch':
      return 'diff'
    default:
      return null
  }
}

export function highlightCodeLines(code: string, langTag?: string | null): HighlightToken[][] {
  const lines = code.split('\n')
  const langKey = resolveHighlightLang(langTag)
  if (!langKey) return lines.map(() => [])
  const spec = SPECS[langKey]
  if (!spec) return lines.map(() => [])

  let inBlockComment = false
  return lines.map((line) => {
    const tokens: HighlightToken[] = []
    if (!line) return tokens

    if (spec.isDiff) {
      if (line.startsWith('+++') || line.startsWith('---') || line.startsWith('@@')) {
        tokens.push({ start: 0, end: line.length, kind: 'meta' })
      } else if (line.startsWith('+')) {
        tokens.push({ start: 0, end: line.length, kind: 'added' })
      } else if (line.startsWith('-')) {
        tokens.push({ start: 0, end: line.length, kind: 'removed' })
      }
      return tokens
    }

    let i = 0
    const len = line.length

    while (i < len) {
      if (inBlockComment && spec.blockCommentEnd) {
        const end = line.indexOf(spec.blockCommentEnd, i)
        if (end === -1) {
          tokens.push({ start: i, end: len, kind: 'comment' })
          break
        }
        tokens.push({ start: i, end: end + spec.blockCommentEnd.length, kind: 'comment' })
        i = end + spec.blockCommentEnd.length
        inBlockComment = false
        continue
      }

      const ch = line[i]
      if (ch === ' ' || ch === '\t') {
        i += 1
        continue
      }

      if (spec.lineComment && line.startsWith(spec.lineComment, i)) {
        tokens.push({ start: i, end: len, kind: 'comment' })
        break
      }

      if (spec.dashComment && line.startsWith('--', i)) {
        tokens.push({ start: i, end: len, kind: 'comment' })
        break
      }

      if (spec.hashComment && ch === '#') {
        tokens.push({ start: i, end: len, kind: 'comment' })
        break
      }

      if (spec.blockCommentStart && spec.blockCommentEnd && line.startsWith(spec.blockCommentStart, i)) {
        const end = line.indexOf(spec.blockCommentEnd, i + spec.blockCommentStart.length)
        if (end === -1) {
          tokens.push({ start: i, end: len, kind: 'comment' })
          inBlockComment = true
          break
        }
        tokens.push({ start: i, end: end + spec.blockCommentEnd.length, kind: 'comment' })
        i = end + spec.blockCommentEnd.length
        continue
      }

      if (ch === '"' || ch === "'" || ch === '`') {
        const quote = ch
        let j = i + 1
        while (j < len) {
          if (line[j] === '\\') {
            j += 2
            continue
          }
          if (line[j] === quote) {
            j += 1
            break
          }
          j += 1
        }
        let kind: TokenClass = 'string'
        if (spec.isJson && quote === '"') {
          let k = j
          while (k < len && (line[k] === ' ' || line[k] === '\t')) k += 1
          if (line[k] === ':') kind = 'meta'
        }
        tokens.push({ start: i, end: j, kind })
        i = j
        continue
      }

      if (spec.metaPrefix && (ch === '@' || (ch === '#' && (line[i + 1] === '[' || line[i + 1] === '!' || /[a-z]/i.test(line[i + 1] ?? ''))))) {
        let j = i + 1
        while (j < len && /[\w![\]-]/.test(line[j])) j += 1
        tokens.push({ start: i, end: j, kind: 'meta' })
        i = j
        continue
      }

      if (/[0-9]/.test(ch)) {
        let j = i + 1
        while (j < len && /[\da-fA-FxXoObB._eE+-]/.test(line[j])) j += 1
        tokens.push({ start: i, end: j, kind: 'number' })
        i = j
        continue
      }

      if (/[A-Za-z_$]/.test(ch)) {
        let j = i + 1
        while (j < len && /[\w$]/.test(line[j])) j += 1
        const word = line.slice(i, j)
        if (spec.keywords.has(word)) {
          tokens.push({ start: i, end: j, kind: 'keyword' })
        } else if (spec.literals.has(word)) {
          tokens.push({ start: i, end: j, kind: 'literal' })
        } else if (line[j] === '(') {
          tokens.push({ start: i, end: j, kind: 'function' })
        } else if (/^[A-Z][A-Za-z0-9_]*$/.test(word) && word.length > 1) {
          tokens.push({ start: i, end: j, kind: 'type' })
        }
        i = j
        continue
      }

      i += 1
    }

    return tokens
  })
}
