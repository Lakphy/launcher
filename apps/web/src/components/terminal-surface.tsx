import * as stylex from '@stylexjs/stylex'
import { GhosttyCore } from '@wterm/ghostty'
import { Terminal, type TerminalHandle } from '@wterm/react'
import { useEffect, useRef, useState } from 'react'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts } from '@/styles/tokens.stylex'

const styles = stylex.create({
  root: {
    width: '100%',
    height: '100%',
    backgroundColor: colors.terminal,
    overflow: 'hidden',
    position: 'relative',
  },
  status: {
    position: 'absolute',
    inset: 0,
    display: 'grid',
    placeItems: 'center',
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
})

function encodeUtf8Base64(text: string): string {
  const bytes = new TextEncoder().encode(text)
  let binary = ''
  for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i])
  return btoa(binary)
}

function decodeBase64Bytes(base64: string): Uint8Array {
  const binary = atob(base64)
  const out = new Uint8Array(binary.length)
  for (let i = 0; i < binary.length; i++) out[i] = binary.charCodeAt(i)
  return out
}

export function TerminalSurface({
  terminalId,
  cwd,
  visible = true,
  onTitleChange,
}: {
  terminalId: string
  cwd: string
  visible?: boolean
  onTitleChange?: (title: string) => void
}) {
  const { client, connectionCount } = useDaemon()
  const { t } = useI18n()
  const termRef = useRef<TerminalHandle | null>(null)
  const [core, setCore] = useState<GhosttyCore | null>(null)
  const [error, setError] = useState<
    { key: 'terminal.transport_failed' | 'terminal.process_exited' } | { text: string } | null
  >(null)
  const [ready, setReady] = useState(false)
  const sizeRef = useRef({ cols: 80, rows: 24 })
  const openedRef = useRef(false)

  useEffect(() => {
    let active = true
    // wterm measures cell width on mount and caches it until the container resizes.
    const cellFont = document.fonts?.load('13px "Google Sans Code"', 'W').catch(() => {})
    void Promise.all([GhosttyCore.load(), cellFont])
      .then(([loaded]) => {
        if (active) setCore(loaded)
      })
      .catch((cause) => {
        if (active) setError({ text: cause instanceof Error ? cause.message : String(cause) })
      })
    return () => {
      active = false
    }
  }, [])

  useEffect(() => {
    if (!client || !core) return
    let active = true
    openedRef.current = false
    const unsubscribe = client.subscribe(terminalId, terminalId, (wire) => {
      if (!active) return
      if (wire.event.kind === 'terminalOutput') {
        const rawPayload = wire.event.payload
        const encoded =
          typeof rawPayload === 'string'
            ? rawPayload
            : rawPayload &&
                typeof rawPayload === 'object' &&
                'data' in rawPayload &&
                typeof (rawPayload as { data?: unknown }).data === 'string'
              ? (rawPayload as { data: string }).data
              : null
        if (encoded) {
          try {
            const bytes = decodeBase64Bytes(encoded)
            termRef.current?.write(bytes)
          } catch {
            // Ignore malformed chunk.
          }
        }
      } else if (wire.event.kind === 'terminalError') {
        const rawPayload = wire.event.payload
        const msg =
          rawPayload &&
          typeof rawPayload === 'object' &&
          'message' in rawPayload &&
          typeof (rawPayload as { message?: unknown }).message === 'string'
            ? { text: (rawPayload as { message: string }).message }
            : { key: 'terminal.transport_failed' as const }
        setError(msg)
      } else if (wire.event.kind === 'terminalExited') {
        setError({ key: 'terminal.process_exited' })
      }
    })

    const initialSize = sizeRef.current
    void client
      .request(
        {
          type: 'openTerminal',
          cwd,
          cols: initialSize.cols,
          rows: initialSize.rows,
        },
        terminalId,
        terminalId,
      )
      .then(() => {
        if (!active) return
        openedRef.current = true
        setError(null)
        setReady(true)
        // Sync actual measured terminal dimensions in case autoResize fired
        // before openTerminal resolved (prevents PTY staying stuck at 80x24).
        const latest = sizeRef.current
        if (latest.cols !== initialSize.cols || latest.rows !== initialSize.rows) {
          void client.notify(
            { type: 'resizeTerminal', cols: latest.cols, rows: latest.rows },
            terminalId,
            terminalId,
          )
        }
      })
      .catch((cause) => {
        if (active) setError({ text: cause instanceof Error ? cause.message : String(cause) })
      })

    return () => {
      active = false
      openedRef.current = false
      unsubscribe()
      void client.request({ type: 'closeTerminal' }, terminalId, terminalId).catch(() => {})
    }
  }, [client, core, cwd, terminalId, connectionCount])

  useEffect(() => {
    if (!visible || !ready || !client) return
    const frame = window.requestAnimationFrame(() => {
      const latest = sizeRef.current
      if (latest.cols > 0 && latest.rows > 0) {
        void client.notify(
          { type: 'resizeTerminal', cols: latest.cols, rows: latest.rows },
          terminalId,
          terminalId,
        )
      }
      termRef.current?.focus?.()
    })
    return () => window.cancelAnimationFrame(frame)
  }, [visible, ready, client, terminalId])

  return (
    <div {...stylex.props(styles.root)}>
      {core ? (
        <Terminal
          ref={termRef}
          className="launcher-terminal"
          core={core}
          autoResize
          onTitle={onTitleChange}
          onData={(data: string) => {
            if (!client || !openedRef.current) return
            void client.notify(
              { type: 'writeTerminal', data: encodeUtf8Base64(data) },
              terminalId,
              terminalId,
            )
          }}
          onResize={(cols: number, rows: number) => {
            sizeRef.current = { cols, rows }
            if (!client || !openedRef.current) return
            void client.notify(
              { type: 'resizeTerminal', cols, rows },
              terminalId,
              terminalId,
            )
          }}
        />
      ) : !error ? (
        <div {...stylex.props(styles.status)}>{t('terminal.starting')}</div>
      ) : null}
      {error ? (
        <div {...stylex.props(styles.status)}>{'key' in error ? t(error.key) : error.text}</div>
      ) : null}
    </div>
  )
}
