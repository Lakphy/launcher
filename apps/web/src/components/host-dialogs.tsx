import * as stylex from '@stylexjs/stylex'
import { useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { useI18n } from '@/lib/i18n'
import { Button, ModalDescription, ModalDialog, ModalTitle, TextField } from './primitives'

const styles = stylex.create({
  form: {
    display: 'flex',
    flexDirection: 'column',
    gap: 14,
    padding: 20,
    overflowY: 'auto',
    minHeight: 0,
  },
  message: { whiteSpace: 'pre-wrap', overflowWrap: 'anywhere' },
  actions: { display: 'flex', justifyContent: 'flex-end', gap: 8 },
})

interface Request {
  id: number
  scope: object
  title: string
  initial?: string
  finish: (value: string | null) => void
}

function HostDialog({ request }: { request: Request }) {
  const { t } = useI18n()
  const [value, setValue] = useState(request.initial ?? '')
  const path = request.initial !== undefined
  const cancel = () => request.finish(null)
  return (
    <ModalDialog open onOpenChange={(open) => { if (!open) cancel() }}>
      <form
        {...stylex.props(styles.form)}
        onKeyDown={(event) => {
          if (event.nativeEvent.isComposing) return
          if (event.key === 'Escape') {
            event.preventDefault()
            event.stopPropagation()
            cancel()
          }
        }}
        onSubmit={(event) => {
          event.preventDefault()
          event.stopPropagation()
          if (!path || value.trim()) request.finish(value)
        }}
      >
        <ModalTitle xstyle={styles.message}>{path ? request.title : t('common.confirm')}</ModalTitle>
        {path ? (
          <TextField
            autoFocus mono size="lg" aria-label={request.title}
            autoComplete="off" spellCheck={false}
            value={value} onChange={(event) => setValue(event.target.value)}
            onFocus={(event) => event.currentTarget.select()}
          />
        ) : (
          <ModalDescription xstyle={styles.message}>{request.title}</ModalDescription>
        )}
        <div {...stylex.props(styles.actions)}>
          <Button onClick={cancel} autoFocus={!path}>{t('common.cancel')}</Button>
          <Button type="submit" variant="primary" disabled={path && !value.trim()}>{t('common.confirm')}</Button>
        </div>
      </form>
    </ModalDialog>
  )
}

// Keep the original request exclusive. A double click or a late dismissal
// cannot approve, supersede or leave another operation waiting indefinitely.
export function useHostDialogs(owner?: unknown) {
  const [request, setRequest] = useState<Request | null>(null)
  const pending = useRef<Request | null>(null)
  const sequence = useRef(0)
  const scope = useMemo(() => ({ owner }), [owner])
  const active = useRef<object | null>(null)
  useLayoutEffect(() => {
    active.current = scope
    return () => {
      active.current = null
      pending.current?.finish(null)
    }
  }, [scope])

  const show = useCallback((title: string, initial?: string): Promise<string | null> => {
    if (active.current !== scope || pending.current) return Promise.resolve(null)
    return new Promise((resolve) => {
      const next: Request = {
        id: ++sequence.current, scope, title, initial,
        finish(value) {
          if (pending.current !== next) return
          pending.current = null
          if (active.current) setRequest(null)
          resolve(value)
        },
      }
      pending.current = next
      setRequest(next)
    })
  }, [scope])
  const askPath = useCallback((title: string, initial = '') => show(title, initial), [show])
  const askConfirm = useCallback(async (message: string) => (await show(message)) !== null, [show])
  const dialogs: ReactNode = request?.scope === scope && <HostDialog key={request.id} request={request} />
  return { askPath, askConfirm, dialogs }
}
