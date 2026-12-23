import type { RequestOptions, ResponsePayload } from '@launcher/client'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { act } from 'react'
import { createRoot } from 'react-dom/client'
import { afterEach, expect, test, vi } from 'vitest'
import { daemonKeys } from '@/lib/daemon-api'
import { browserProviderProbeStorage, readProviderProbeCache, writeProviderProbeCache } from '@/lib/provider-probe-cache'
import { useProviderProbe } from './use-daemon-data'
import { useProviderUpdate } from './use-provider-update'

const client = vi.hoisted(() => ({ request: vi.fn() }))
vi.mock('@/lib/daemon-context', () => ({
  useDaemon: () => ({ client, config: { address: 'test' }, phase: 'connected' }),
}))
vi.mock('@/components/launcher-icon', () => ({ providerMeta: () => ({ shortName: 'Pi' }) }))
vi.mock('@ui-sdk/react/toast', () => ({
  toast: Object.assign(vi.fn(), { success: vi.fn(), error: vi.fn() }),
}))

afterEach(() => {
  vi.unstubAllGlobals()
  vi.clearAllMocks()
  client.request.mockReset()
})

test('a remounted picker can cancel its update and keeps the verified version without retrying', async () => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const probe = {
    provider: 'pi' as const, installed: true, path: '/pi',
    version: '1.0.0', models: [], agent_presets: [],
  }
  const cache = new QueryClient()
  const root = createRoot(document.createElement('div'))
  let view!: ReturnType<typeof useProviderUpdate>
  let finish!: (value: ResponsePayload) => void
  let report!: NonNullable<RequestOptions['onUpdateProgress']>
  client.request.mockImplementationOnce((_command, _session, _runtime, options: RequestOptions) => {
    report = options.onUpdateProgress!
    return new Promise<ResponsePayload>((resolve) => { finish = resolve })
  }).mockResolvedValueOnce({ type: 'ack' })
  function Picker({ loaded }: { loaded: boolean }) {
    // The installer may remove the old executable before writing its replacement.
    view = useProviderUpdate('pi', loaded ? probe : undefined, null)
    return null
  }
  const mount = (key: string) => act(async () => root.render(
    <QueryClientProvider client={cache}><Picker key={key} loaded={key === 'picker'} /></QueryClientProvider>,
  ))
  await mount('picker')
  let done!: Promise<void>
  await act(async () => {
    done = view.activate()
    void view.activate()
    report('first', 'installing')
  })
  await mount('settings')
  expect(view.canCancel).toBe(true)
  await act(async () => { await view.activate() })
  expect(client.request).toHaveBeenLastCalledWith({
    type: 'cancelProviderUpdate', provider: 'pi', updateRequestId: 'first',
  })
  expect(view.busy).toBe(true)
  expect(view.canCancel).toBe(false)
  await act(async () => report('first', 'verifying'))
  expect(view.canCancel).toBe(false)
  await act(async () => {
    finish({ type: 'providerUpdateFailed', probe, failure: { type: 'cancelled' }, version: '2.0.0' })
    await done
  })
  expect(view.busy).toBe(false)
  expect(client.request).toHaveBeenCalledTimes(2)
  expect(cache.getQueryData(daemonKeys.provider('test', 'pi', null))).toMatchObject({ version: '2.0.0' })
  expect(toast).toHaveBeenCalledWith(expect.stringContaining('2.0.0'))
  expect(toast.success).not.toHaveBeenCalled()
  await act(async () => root.unmount())
  cache.clear()
})

test.each([false, true])('a slow catalog read cannot overwrite the verified version in either cache (cached instance %s)', async (warm) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true)
  const probe = {
    provider: 'pi' as const, installed: true, path: '/pi',
    version: '1.0.0', models: [], agent_presets: [],
  }
  const cache = new QueryClient()
  const key = daemonKeys.provider('test', 'pi', null)
  cache.setQueryData(daemonKeys.settings('test'), {})
  cache.setQueryData(key, probe)
  if (warm) {
    writeProviderProbeCache(browserProviderProbeStorage(), 'test', 'pi', null, {
      ...probe, instance_id: 'prior-instance', catalog_source: 'live',
    })
  }
  const root = createRoot(document.createElement('div'))
  let view!: ReturnType<typeof useProviderUpdate>
  let refetch!: () => Promise<unknown>
  let finishProbe!: (value: ResponsePayload) => void
  client.request.mockImplementationOnce(() => new Promise<ResponsePayload>((resolve) => {
    finishProbe = resolve
  })).mockResolvedValueOnce({ type: 'providerProbe', probe, version: '2.0.0' })
  function Settings() {
    const query = useProviderProbe('pi')
    refetch = query.refetch
    view = useProviderUpdate('pi', query.data, null)
    return null
  }
  try {
    await act(async () => root.render(
      <QueryClientProvider client={cache}><Settings /></QueryClientProvider>,
    ))
    await act(async () => {
      const pending = refetch()
      expect(client.request).toHaveBeenCalledWith(expect.objectContaining({
        type: 'probeProvider', discoverModels: !warm, probeVersion: !warm,
      }))
      await view.activate()
      finishProbe({ type: 'providerProbe', probe, version: '1.0.0' })
      await pending
    })
    // A cancelled light probe must not start another discovery when the
    // verified CLI has a different instance or catalog generation.
    expect(client.request).toHaveBeenCalledTimes(2)
    expect(cache.getQueryData(key)).toMatchObject({ version: '2.0.0' })
    expect(readProviderProbeCache(browserProviderProbeStorage(), 'test', 'pi')?.data.version).toBe('2.0.0')
    expect(readProviderProbeCache(window.localStorage, 'test', 'pi')).toBeUndefined()
  } finally {
    await act(async () => root.unmount())
    cache.clear()
  }
})
