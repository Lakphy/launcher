import { hostReadScope, isHostPreview, publicImageUrl, resolveHostFile } from '@launcher/client'
import { useQuery } from '@tanstack/react-query'
import { useDaemon } from '@/lib/daemon-context'
import * as stylex from '@stylexjs/stylex'
import {
  createContext,
  memo,
  useContext,
  useEffect,
  useMemo,
  useState,
  type ReactNode,
} from 'react'
import ReactMarkdown from 'react-markdown'
import remarkGfm from 'remark-gfm'
import { useCopyFeedback } from '@/hooks/use-copy-feedback'
import { useAppearance } from '@/lib/appearance'
import { useI18n } from '@/lib/i18n'
import { mendStreamingMarkdown, PENDING_LINK_URL } from '@/lib/markdown-mend'
import { renderMathAsync, renderMathSync, splitMathSegments } from '@/lib/math-render'
import { highlightCodeLines, type TokenClass } from '@/lib/syntax-highlight'
import { transcriptLinkRoute, type TranscriptLinkRoute } from '@/lib/transcript-links'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { IconButton } from './primitives'

export const TranscriptLinkContext = createContext<{
  cwd: string | null
  base?: string
  onOpenLink: (target: TranscriptLinkRoute) => void
  onPreviewImage?: (src: string, alt: string) => void
  searchQuery?: string
}>({
  cwd: null,
  onOpenLink: () => {},
})

const styles = stylex.create({
  codeCard: {
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.inset,
    overflow: 'hidden',
    marginBlock: 4,
  },
  codeHeader: {
    height: 28,
    paddingLeft: 10,
    paddingRight: 4,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
  },
  codeLang: {
    fontSize: '12.5px',
    fontWeight: 500,
    color: colors.textGhost,
    textTransform: 'lowercase',
    userSelect: 'none',
  },
  codePre: {
    margin: 0,
    paddingBlock: 8,
    paddingInline: 10,
    overflowX: 'auto',
    fontFamily: fonts.mono,
    fontSize: fonts.code,
    lineHeight: 1.5,
    color: colors.text,
  },
  pendingLink: {
    textDecoration: 'underline',
    textDecorationColor: colors.textTertiary,
    textUnderlineOffset: '3px',
    opacity: 0.72,
    cursor: 'default',
  },
  tokKeyword: { color: colors.text, fontWeight: 500 },
  tokType: { color: colors.syntaxType },
  tokFunction: { color: colors.syntaxType },
  tokString: { color: colors.syntaxString },
  tokNumber: { color: colors.syntaxNumber },
  tokLiteral: { color: colors.syntaxNumber },
  tokMeta: { color: colors.textTertiary },
  tokComment: { color: colors.textGhost, fontStyle: 'italic' },
  tokAdded: { color: colors.success },
  tokRemoved: { color: colors.danger },
  mathBlock: {
    display: 'block',
    overflowX: 'auto',
    paddingBlock: 6,
    textAlign: 'center',
  },
  mathInline: {
    display: 'inline',
  },
  imgBtn: {
    display: 'inline-block',
    padding: 0,
    borderWidth: 0,
    backgroundColor: 'transparent',
    cursor: 'zoom-in',
  },
})

function tokenStyle(kind: TokenClass) {
  switch (kind) {
    case 'keyword':
      return styles.tokKeyword
    case 'type':
      return styles.tokType
    case 'function':
      return styles.tokFunction
    case 'string':
      return styles.tokString
    case 'number':
      return styles.tokNumber
    case 'literal':
      return styles.tokLiteral
    case 'meta':
      return styles.tokMeta
    case 'comment':
      return styles.tokComment
    case 'added':
      return styles.tokAdded
    case 'removed':
      return styles.tokRemoved
  }
}

export const HighlightedCodeBlock = memo(function HighlightedCodeBlock({
  code,
  language,
}: {
  code: string
  language: string
}) {
  const { copied, copyText } = useCopyFeedback()
  const { t } = useI18n()
  const lines = useMemo(() => code.replace(/\n$/, '').split('\n'), [code])
  const tokenLines = useMemo(() => highlightCodeLines(code.replace(/\n$/, ''), language), [code, language])

  return (
    <div {...stylex.props(styles.codeCard)}>
      <div {...stylex.props(styles.codeHeader)}>
        <span {...stylex.props(styles.codeLang)}>{language || 'text'}</span>
        <IconButton
          icon={copied ? 'check' : 'copy'}
          size="sm"
          aria-label={copied ? t('common.copied') : t('common.copy_code')}
          onClick={() => void copyText(code)}
        />
      </div>
      <pre {...stylex.props(styles.codePre)}>
        <code>
          {lines.map((line, lineIdx) => {
            const tokens = tokenLines[lineIdx] ?? []
            if (tokens.length === 0) {
              return (
                <span key={lineIdx}>
                  {line}
                  {lineIdx < lines.length - 1 ? '\n' : ''}
                </span>
              )
            }
            const parts: ReactNode[] = []
            let cursor = 0
            for (const tok of tokens) {
              if (tok.start > cursor) {
                parts.push(line.slice(cursor, tok.start))
              }
              parts.push(
                <span key={`${lineIdx}:${tok.start}`} {...stylex.props(tokenStyle(tok.kind))}>
                  {line.slice(tok.start, tok.end)}
                </span>,
              )
              cursor = tok.end
            }
            if (cursor < line.length) {
              parts.push(line.slice(cursor))
            }
            return (
              <span key={lineIdx}>
                {parts}
                {lineIdx < lines.length - 1 ? '\n' : ''}
              </span>
            )
          })}
        </code>
      </pre>
    </div>
  )
})

function MathFormula({ expression, display }: { expression: string; display: boolean }) {
  const key = `${display ? 'D' : 'I'}:${expression}`
  const syncHtml = renderMathSync(expression, display)
  const [asyncResult, setAsyncResult] = useState<{ key: string; html: string | null } | null>(null)

  useEffect(() => {
    if (syncHtml !== undefined) return
    let active = true
    void renderMathAsync(expression, display).then((rendered) => {
      if (active) setAsyncResult({ key, html: rendered })
    })
    return () => {
      active = false
    }
  }, [expression, display, key, syncHtml])

  const html = syncHtml !== undefined ? syncHtml : asyncResult?.key === key ? asyncResult.html : null

  if (!html) {
    return (
      <code title="LaTeX expression">
        {display ? `$$${expression}$$` : `$${expression}$`}
      </code>
    )
  }

  return (
    <span
      {...stylex.props(display ? styles.mathBlock : styles.mathInline)}
      title="Right-click to copy LaTeX expression"
      onContextMenu={(e) => {
        e.preventDefault()
        void navigator.clipboard?.writeText(expression)
      }}
      dangerouslySetInnerHTML={{ __html: html }}
    />
  )
}

function renderRichText(
  text: string,
  renderMath: boolean,
  searchQuery?: string,
): ReactNode {
  const segments = renderMath ? splitMathSegments(text) : null
  if (!segments) {
    return highlightSearchMatches(text, searchQuery)
  }
  return segments.map((seg, idx) => {
    if (seg.type === 'text') {
      return <span key={idx}>{highlightSearchMatches(seg.value, searchQuery)}</span>
    }
    return (
      <MathFormula
        key={idx}
        expression={seg.value}
        display={seg.type === 'display-math'}
      />
    )
  })
}

function highlightSearchMatches(text: string, query?: string): ReactNode {
  const needle = query?.trim()
  if (!needle) return text
  const lower = text.toLowerCase()
  const lowerNeedle = needle.toLowerCase()
  let idx = lower.indexOf(lowerNeedle)
  if (idx === -1) return text
  const parts: ReactNode[] = []
  let start = 0
  let key = 0
  while (idx !== -1) {
    if (idx > start) parts.push(text.slice(start, idx))
    parts.push(
      <mark key={key++} className="launcher-search-mark">
        {text.slice(idx, idx + needle.length)}
      </mark>,
    )
    start = idx + needle.length
    idx = lower.indexOf(lowerNeedle, start)
  }
  if (start < text.length) parts.push(text.slice(start))
  return parts
}

function enhanceChildren(
  children: ReactNode,
  renderMath: boolean,
  searchQuery?: string,
): ReactNode {
  if (typeof children === 'string') {
    return renderRichText(children, renderMath, searchQuery)
  }
  if (Array.isArray(children)) {
    return children.map((child, idx) =>
      typeof child === 'string' ? (
        <span key={idx}>{renderRichText(child, renderMath, searchQuery)}</span>
      ) : (
        child
      ),
    )
  }
  return children
}

const REMARK_PLUGINS = [remarkGfm]

export function WorkspaceImage({ src, alt, preview, hostPath }: {
  src: string
  alt: string
  hostPath?: boolean
  preview?: (src: string, alt: string) => void
}) {
  const { cwd, base, onPreviewImage } = useContext(TranscriptLinkContext)
  const { client, config, connectionCount, phase } = useDaemon()
  const { t } = useI18n()
  const direct = hostPath ? null : /^data:image\/(png|jpe?g|gif|webp);base64,/i.test(src) ? src : publicImageUrl(src)
  const target = hostPath ? { kind: 'file' as const, path: src } : direct ? null : transcriptLinkRoute(src, base)
  const resource = useQuery({
    queryKey: ['daemon', config?.address, 'host-image', connectionCount, ...hostReadScope(client), cwd, base, hostPath, direct ? null : src],
    queryFn: async () => {
      if (!client || !cwd || target?.kind !== 'file') throw new Error(t('files.unavailable_image'))
      return (await resolveHostFile(client, cwd, target, true)).image_data_url
    },
    enabled: Boolean(client && cwd && phase === 'connected' && target?.kind === 'file'),
    retry: false,
    gcTime: 0,
    staleTime: 60_000,
  })
  const image = direct ?? (phase === 'connected' ? resource.data : null)
  if (!image) return <span role="status">{resource.isFetching ? t('files.loading') :
    resource.error?.message ?? t('files.unavailable_image')}</span>
  const open = preview ?? onPreviewImage
  const element = <img src={image} alt={alt} loading="lazy"
    style={hostPath ? { maxWidth: '100%', maxHeight: '100%', objectFit: 'contain' } : undefined} />
  return open ? <button type="button" onClick={() => open(image, alt)} {...stylex.props(styles.imgBtn)}>
    {element}
  </button> : element
}

export const MarkdownView = memo(function MarkdownView({
  content,
  streaming = false,
  variant = 'body',
}: {
  content: string
  streaming?: boolean
  variant?: 'body' | 'user' | 'compact'
}) {
  const { renderMath } = useAppearance()
  const { base, onOpenLink, searchQuery } = useContext(TranscriptLinkContext)

  const displayContent = useMemo(
    () => (streaming ? mendStreamingMarkdown(content) : content),
    [content, streaming],
  )

  const components = useMemo(
    () => ({
      p: ({ children }: { children?: ReactNode }) => (
        <p>{enhanceChildren(children, renderMath, searchQuery)}</p>
      ),
      li: ({ children }: { children?: ReactNode }) => (
        <li>{enhanceChildren(children, renderMath, searchQuery)}</li>
      ),
      td: ({ children }: { children?: ReactNode }) => (
        <td>{enhanceChildren(children, renderMath, searchQuery)}</td>
      ),
      th: ({ children }: { children?: ReactNode }) => (
        <th>{enhanceChildren(children, renderMath, searchQuery)}</th>
      ),
      pre: ({ children }: { children?: ReactNode }) => <>{children}</>,
      code: ({
        className,
        children,
      }: {
        className?: string
        children?: ReactNode
      }) => {
        const text = String(children ?? '')
        const match = /language-([^\s]+)/.exec(className ?? '')
        const isBlock = Boolean(match) || text.includes('\n')
        if (!isBlock) {
          return <code>{children}</code>
        }
        return <HighlightedCodeBlock code={text} language={match?.[1] ?? ''} />
      },
      a: ({ href, children }: { href?: string; children?: ReactNode }) => {
        if (!href || href === PENDING_LINK_URL) {
          return <span {...stylex.props(styles.pendingLink)}>{children}</span>
        }
        const target = transcriptLinkRoute(href, base)
        if (target.kind === 'blocked') return <span>{children}</span>
        if (target.kind === 'external' && !isHostPreview(target.url)) {
          return (
            <a href={href} target="_blank" rel="noreferrer noopener">
              {children}
            </a>
          )
        }
        return (
          <a
            href="#"
            onClick={(event) => {
              event.preventDefault()
              onOpenLink(target)
            }}
          >
            {children}
          </a>
        )
      },
      img: ({ src, alt }: { src?: string; alt?: string }) => {
        return src ? <WorkspaceImage src={src} alt={alt ?? ''} /> : null
      },
    }),
    [base, onOpenLink, renderMath, searchQuery],
  )

  return (
    <div className="launcher-md" data-variant={variant}>
      <ReactMarkdown remarkPlugins={REMARK_PLUGINS} components={components}
        urlTransform={(url) => url}>
        {displayContent}
      </ReactMarkdown>
    </div>
  )
})
