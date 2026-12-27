import type { LauncherClient, ProviderKind, ProviderProbeResult, ProviderUpdateStage } from '@launcher/client'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { useSyncExternalStore } from 'react'
import { providerMeta } from '@/components/launcher-icon'
import { daemonScopeKey } from '@/lib/connection'
import { daemonKeys, updateProviderClient } from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { browserProviderProbeStorage, writeProviderProbeCache } from '@/lib/provider-probe-cache'

// The picker can close while the install continues. Its settings page should
// still show the same progress and target exactly the same request on cancel.
type Progress = { stage: 'starting' } | { stage: ProviderUpdateStage | 'cancelling', id: string }
const active = new WeakMap<LauncherClient, Map<ProviderKind, Progress>>()
const listeners = new Set<() => void>()
function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

export function useProviderUpdate(
  provider: ProviderKind,
  probe: ProviderProbeResult | undefined,
  override: string | null,
  onSuccess?: () => void,
) {
  const { client, config } = useDaemon()
  const { t } = useI18n()
  const cache = useQueryClient()
  const progress = useSyncExternalStore(subscribe, () => client && active.get(client)?.get(provider))
  const canCancel = progress?.stage === 'installing' || progress?.stage === 'installingNpm'
  const labels = {
    starting: 'models.updating_client',
    installing: 'models.cancel_install',
    installingNpm: 'models.cancel_npm_install',
    verifying: 'models.verifying_client',
    cancelling: 'models.cancelling_update',
  }

  async function activate() {
    if (!client || !config) return
    const operations = active.get(client) ?? new Map<ProviderKind, Progress>()
    active.set(client, operations)
    // Ignore a second click from a stale render, especially across retries.
    if (operations.get(provider) !== progress) return
    function publish(next?: Progress) {
      if (next) operations.set(provider, next)
      else operations.delete(provider)
      for (const listener of listeners) listener()
    }
    if (progress) {
      if (!canCancel) return
      const pending = { stage: 'cancelling', id: progress.id } as const
      publish(pending)
      try {
        await client.request({ type: 'cancelProviderUpdate', provider, updateRequestId: progress.id })
      } catch (error) {
        if (operations.get(provider) === pending) {
          publish(progress)
          toast.error(error instanceof Error ? error.message : String(error))
        }
      }
      return
    }
    // Only starting a new update needs a path. Cancellation targets the
    // request even when the installer has temporarily removed the binary.
    if (!probe?.path) return
    publish({ stage: 'starting' })
    try {
      const { fresh, failure } = await updateProviderClient(client, provider, probe.path,
        (id, stage) => publish({ id, stage }))
      // A version probe has only the fallback model list. Keep the live
      // catalog when an installation did not complete.
      const data = failure ? { ...probe, version: fresh.version, installed: fresh.installed, path: fresh.path } : fresh
      const scopeKey = daemonScopeKey(config)
      const key = daemonKeys.provider(scopeKey, provider, override)
      // A catalog scan that started during installation may still report
      // the previous version, even after the installer has verified the new one.
      await cache.cancelQueries({ queryKey: key, exact: true })
      cache.setQueryData(key, data)
      writeProviderProbeCache(browserProviderProbeStorage(), scopeKey, provider, override, data)
      const name = providerMeta(provider).shortName
      const version = fresh.version ? 'v' + fresh.version : t('models.version_unknown')
      if (failure?.type === 'cancelled') toast(t('models.update_cancelled', { provider: name, version }))
      else if (failure?.type === 'timedOut') toast.error(t('models.update_timeout', { provider: name, version }))
      else if (failure) toast.error(t('models.update_failed', { provider: name, error: failure.message }))
      else {
        toast.success(t('models.client_updated', { provider: name }))
        onSuccess?.()
      }
    } catch (error) {
      toast.error(error instanceof Error ? error.message : String(error))
    } finally {
      publish()
    }
  }

  return { busy: !!progress, canCancel, activate, label: t(progress ? labels[progress.stage] : 'providers.update_cli') }
}
