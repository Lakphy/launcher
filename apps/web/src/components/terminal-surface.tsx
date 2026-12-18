import * as stylex from '@stylexjs/stylex'
import type { TerminalStatus, TerminalTarget } from '@launcher/client'
import { toast } from '@ui-sdk/react/toast'
import { GhosttyCore } from '@wterm/ghostty'
import { useEffect, useEffectEvent, useRef, useState } from 'react'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import wasmPath from '@/lib/ghostty-vt.wasm?url'
import { WebTerminal } from '@/lib/web-terminal'
import { colors, fonts } from '@/styles/tokens.stylex'
import { Button } from './primitives'

const styles = stylex.create({
  root: {
    width: '100%',
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    backgroundColor: colors.terminal,
    overflow: 'hidden',
  },
  display: { flex: 1, minHeight: 0 },
  bar: {
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'center',
    gap: 6,
    padding: '4px 8px',
    borderBottom: `1px solid ${colors.border}`,
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
  label: { flex: 1, overflowWrap: 'anywhere' },
})

function report(cause: unknown) {
  toast.error(cause instanceof Error ? cause.message : String(cause))
}

export function TerminalSurface({
  target,
  visible = true,
  onTitleChange,
}: {
  target: TerminalTarget
  visible?: boolean
  onTitleChange?: (title: string) => void
}) {
  const { client } = useDaemon()
  const { t } = useI18n()
  const container = useRef<HTMLDivElement>(null)
  const [core, setCore] = useState<GhosttyCore | null>(null)
  const [terminal, setTerminal] = useState<WebTerminal | null>(null)
  const session = terminal?.session
  const [status, setStatus] = useState<TerminalStatus>()
  const [error, setError] = useState<string>()
  const onTitle = useEffectEvent((title: string) => onTitleChange?.(title))

  useEffect(() => {
    if (core || !visible) return
    let active = true
    // wterm measures cell width on mount, so initialize in a visible panel.
    const cellFont = document.fonts?.load('13px "Google Sans Code"', 'W').catch(() => {})
    void Promise.all([GhosttyCore.load({ wasmPath }), cellFont])
      .then(([loaded]) => {
        if (active) setCore(loaded)
      })
      .catch((cause) => {
        if (active) setError(String(cause))
      })
    return () => { active = false }
  }, [core, visible])

  useEffect(() => {
    if (!core || !container.current) return
    let active = true
    const emulator = new WebTerminal(container.current, core, target, (title) => onTitle(title), setStatus)
    void emulator.init().then(() => {
      if (active) setTerminal(emulator)
    }).catch((cause) => {
      if (active) setError(String(cause))
    })
    return () => {
      active = false
      emulator.destroy()
    }
  }, [core, target])

  useEffect(() => {
    if (!client || !session) return
    return session.start(client)
  }, [client, session])

  useEffect(() => {
    if (!visible || status?.phase !== 'ready' || !status.writable) return
    const frame = window.requestAnimationFrame(() => terminal?.focus())
    return () => window.cancelAnimationFrame(frame)
  }, [visible, status?.phase, status?.writable, terminal])

  const message = error || status?.error || (
    status?.phase === 'ready'
      ? !status.writable ? t('web.terminal_read_only') : target.terminalId.slice(0, 8)
      : status?.phase === 'exited' ? t('terminal.process_exited')
        : status?.phase === 'disconnected' ? t('web.daemon_connection_closed')
          : status?.phase === 'replaying' ? t('web.terminal_replaying')
            : t('terminal.starting')
  )

  return (
    <div {...stylex.props(styles.root)}>
      {status?.phase !== 'ready' || status.resumable ? (
        <div {...stylex.props(styles.bar)}>
          <span role="status" {...stylex.props(styles.label)}>{message}</span>
          {status?.phase === 'error' && status.resumable ? (
            <Button size="sm" onClick={() => session?.retry()}>{t('common.retry')}</Button>
          ) : null}
          {status?.phase === 'ready' && (status.writable ? (
            <>
              <label>
                <input
                  type="checkbox"
                  checked={status.keepAlive}
                  onChange={(event) => void session?.setKeepAlive(event.target.checked).catch(report)}
                /> {t('web.terminal_keep_alive')}
              </label>
              <Button size="sm" variant="ghost" onClick={() => {
                if (window.confirm(t('web.terminal_terminate_confirm'))) {
                  void session?.terminate().catch(report)
                }
              }}>{t('web.terminal_terminate')}</Button>
            </>
          ) : (
            <Button size="sm" onClick={() => session?.takeControl()}>{t('web.terminal_take_control')}</Button>
          ))}
        </div>
      ) : null}
      {status?.gap ? <div role="status" {...stylex.props(styles.bar)}>{t('web.terminal_gap')}</div> : null}
      <div {...stylex.props(styles.display)}>
        <div
          ref={container}
          className="launcher-terminal wterm"
          role="textbox"
          aria-label={t('right_panel.terminal')}
          aria-multiline="true"
          aria-readonly={!status?.writable}
        />
      </div>
    </div>
  )
}
