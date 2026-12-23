import {
  authorizeComputer, computerAuthorized, computerTaskSelected, observeComputerAccess, selectComputerTask, supportsComputerUse,
  watchComputer, type AgentSession,
} from '@launcher/client'
import { useEffect, useState } from 'react'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { useRuntime } from '@/lib/runtime-context'

export function ComputerUseControls({ session }: { session: AgentSession }) {
  const { t } = useI18n()
  const { client, phase, connectionCount } = useDaemon()
  const runtime = useRuntime().runtimes[session.id]
  const [credential, setCredential] = useState('')
  const [granted, setGranted] = useState(false)
  const [enabled, setEnabled] = useState(false)
  const [watching, setWatching] = useState(false)
  const [image, setImage] = useState<string>()
  const [error, setError] = useState('')
  const rid = runtime?.runtimeId
  const turn = session.turns.at(-1)
  const available = phase === 'connected' && client?.daemonInfo?.capabilities.includes('computerUseDev')
    && supportsComputerUse(session.provider)

  useEffect(() => {
    const sync = () => {
      const authorized = Boolean(client && computerAuthorized(client))
      setGranted(authorized)
      setEnabled(Boolean(client && computerTaskSelected(client, session.id)))
      if (!authorized) { setWatching(false); setImage(undefined) }
    }
    sync()
    const unsubscribe = client && observeComputerAccess(client, sync)
    setCredential('')
    setWatching(false)
    setError('')
    return () => { unsubscribe?.(); if (client) selectComputerTask(client, session.id, false) }
  }, [client, connectionCount, session.id, session.project_id, session.provider, phase])

  useEffect(() => {
    setImage(undefined)
    if (!available || !watching || !client || !rid) return
    return watchComputer(client, session.id, rid, setImage, (message) => {
      setWatching(false)
      setError(message)
    })
  }, [client, rid, session.id, watching, available])

  if (!client || !available) return null
  const authorize = async () => {
    setCredential('')
    try {
      await authorizeComputer(client, credential)
      setGranted(true)
      setError('')
    } catch (cause) { setError(String(cause)) }
  }
  return (
    <details onToggle={(event) => { if (!event.currentTarget.open) setWatching(false) }}
      style={{ padding: '4px 14px', fontSize: 13 }}>
      <summary style={{ cursor: 'pointer' }}>{t('settings.computer_use')}</summary>
      <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 10, paddingBlock: 6 }}>
        {!granted ? <>
          <input type="password" autoComplete="off" aria-label={t('computer_use.invitation')}
            placeholder={t('computer_use.invitation')} value={credential}
            onChange={e => setCredential(e.target.value)}
            onKeyDown={e => { if (e.key === 'Enter') { e.preventDefault(); void authorize() } }} />
          <button type="button" disabled={!credential.trim()} onClick={() => void authorize()}>{t('computer_use.authorize')}</button>
        </> : !runtime ? (
          <label><input type="checkbox" checked={enabled} onChange={event => {
            selectComputerTask(client, session.id, event.target.checked)
          }} /> {t('computer_use.start_for_task')}</label>
        ) : <>
          <button type="button" onClick={() => { setError(''); setWatching(!watching) }}>
            {t(watching ? 'computer_use.close_preview' : 'computer_use.watch')}
          </button>
          {turn?.status === 'running' && <button type="button" onClick={() => {
            void client.request({ type: 'stopComputerUse', turnId: turn.id }, session.id, runtime.runtimeId)
              .catch(error => setError(String(error)))
          }}>{t('computer_use.stop_host')}</button>}
        </>}
      </div>
      {error && <div role="alert">{error}</div>}
      {watching && (image
        ? <img src={image} alt={t('computer_use.watch')} style={{ maxWidth: '100%', maxHeight: '35vh' }} />
        : <div role="status">{t('computer_use.wait_preview')}</div>)}
    </details>
  )
}
