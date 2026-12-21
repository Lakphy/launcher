import { useQueries, useQuery } from '@tanstack/react-query'
import type { ProviderKind } from '@launcher/client'
import { PROVIDERS } from '@/components/launcher-icon'
import { useDaemon } from '@/lib/daemon-context'
import {
  daemonKeys,
  discoverComposerCommands,
  hydrateSession,
  inspectProvider,
  inspectWorkspaceRepositories,
  listComposerFiles,
  loadComposerDrafts,
  loadDaemonSettings,
  loadTaskState,
  loadUsageHistory,
  probeProvider,
  workspaceBranchQuery,
} from '@/lib/daemon-api'
import {
  browserProviderProbeStorage,
  PROVIDER_PROBE_CACHE_STALE_TIME,
  readProviderProbeCache,
  writeProviderProbeCache,
  validatedProviderProbe,
  type ProviderProbeResult,
} from '@/lib/provider-probe-cache'

export function useTaskState() {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.taskState(config?.address ?? 'disconnected'),
    queryFn: () => loadTaskState(requireClient(client)),
    enabled: phase === 'connected' && Boolean(client && config),
  })
}

export function useComposerDrafts() {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.composerDrafts(config?.address ?? 'disconnected'),
    queryFn: () => loadComposerDrafts(requireClient(client)),
    enabled: phase === 'connected' && Boolean(client && config),
    staleTime: Number.POSITIVE_INFINITY,
  })
}

export function useWorkspaceBranches(cwd: string | undefined, observeOnly = false) {
  const { client, config, phase } = useDaemon()
  return useQuery({
    ...workspaceBranchQuery(client!, config?.address ?? 'disconnected', cwd ?? 'none'),
    enabled: !observeOnly && phase === 'connected' && Boolean(client && config && cwd),
    refetchOnWindowFocus: true,
  })
}

export function useWorkspaceRepositories(cwd: string | undefined, enabled: boolean) {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.workspaceRepositories(config?.address ?? 'disconnected', cwd ?? 'none'),
    queryFn: () => inspectWorkspaceRepositories(requireClient(client), cwd!),
    enabled: enabled && phase === 'connected' && Boolean(client && config && cwd),
    staleTime: 5_000,
    refetchOnWindowFocus: true,
    retry: false,
  })
}

export function useWorkspaceGitAccess(cwd: string | undefined) {
  // Only search for nested repositories after the active folder itself
  // has been ruled out as a checkout.
  const branches = useWorkspaceBranches(cwd)
  const branchSnapshot = branches.data
  const outsideCheckout = branchSnapshot === null && branches.isSuccess && branches.fetchStatus === 'idle'
  const repositories = useWorkspaceRepositories(cwd, outsideCheckout)
  const canReview = Boolean(cwd && (branchSnapshot ||
    (branchSnapshot === null && repositories.data?.entries.length)))
  return { branches, canReview, outsideCheckout }
}

export function useComposerFiles(cwd: string | undefined) {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.composerFiles(config?.address ?? 'disconnected', cwd ?? 'none'),
    queryFn: () => listComposerFiles(requireClient(client), cwd!),
    enabled: phase === 'connected' && Boolean(client && config && cwd),
    staleTime: Number.POSITIVE_INFINITY,
  })
}

export function useComposerCommands(
  provider: ProviderKind | undefined,
  cwd: string | undefined,
) {
  const { client, config, phase } = useDaemon()
  const settings = useDaemonSettings()
  const binaryOverride = settings.data && provider
    ? settings.data.provider_binary_overrides?.[provider] ?? null
    : null
  return useQuery({
    queryKey: daemonKeys.slashCommands(
      config?.address ?? 'disconnected',
      provider ?? 'codex',
      cwd ?? 'none',
      binaryOverride,
    ),
    queryFn: () => discoverComposerCommands(
      requireClient(client),
      provider!,
      cwd!,
      binaryOverride,
    ),
    enabled: phase === 'connected' && Boolean(
      client && config && provider && cwd && settings.data,
    ),
    staleTime: Number.POSITIVE_INFINITY,
  })
}

export function useSession(sessionId: string | undefined) {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.session(config?.address ?? 'disconnected', sessionId ?? 'none'),
    queryFn: () => hydrateSession(requireClient(client), sessionId!),
    enabled: phase === 'connected' && Boolean(client && config && sessionId),
    staleTime: 1_000,
  })
}

export function useDaemonSettings() {
  const { client, config, phase } = useDaemon()
  return useQuery({
    queryKey: daemonKeys.settings(config?.address ?? 'disconnected'),
    queryFn: () => loadDaemonSettings(requireClient(client)),
    enabled: phase === 'connected' && Boolean(client && config),
    staleTime: 60_000,
  })
}

export function useProviderProbe(provider: ProviderKind | undefined) {
  const { client, config, phase } = useDaemon()
  const settings = useDaemonSettings()
  const address = config?.address ?? 'disconnected'
  const cached = config && provider
    ? readProviderProbeCache(browserProviderProbeStorage(), address, provider)
    : undefined
  const binaryOverride = settings.data && provider
    ? settings.data.provider_binary_overrides?.[provider] ?? null
    : cached?.binaryOverride ?? null
  const initial = cached?.binaryOverride === binaryOverride ? cached : undefined
  return useQuery({
    queryKey: daemonKeys.provider(
      address,
      provider ?? 'codex',
      binaryOverride,
    ),
    queryFn: async ({ signal }) => {
      if (initial?.data.instance_id) {
        const verified = await validatedProviderProbe(initial, () =>
          probeProvider(requireClient(client), provider!, settings.data!, { discoverModels: false, probeVersion: false }),
        )
        if (verified) return verified
        if (signal.aborted) throw new Error('Probe cancelled')
      }
      const data = await probeProvider(requireClient(client), provider!, settings.data!)
      if (signal.aborted) return data
      writeProviderProbeCache(
        browserProviderProbeStorage(),
        address,
        provider!,
        binaryOverride,
        data,
      )
      return data
    },
    enabled:
      phase === 'connected' &&
      Boolean(client && config && provider && settings.data),
    staleTime: PROVIDER_PROBE_CACHE_STALE_TIME,
  })
}

export function useProviderProbes(enabled = true) {
  const { client, config, phase } = useDaemon()
  const settings = useDaemonSettings()
  const address = config?.address ?? 'disconnected'
  const storage = browserProviderProbeStorage()
  const active = enabled && phase === 'connected' && Boolean(client && config && settings.data)
  const queries = useQueries({
    queries: PROVIDERS.map(({ id }) => {
      const cached = config ? readProviderProbeCache(storage, address, id) : undefined
      const binaryOverride = settings.data
        ? settings.data.provider_binary_overrides?.[id] ?? null
        : cached?.binaryOverride ?? null
      const initial = cached?.binaryOverride === binaryOverride ? cached : undefined
      return {
        queryKey: daemonKeys.provider(address, id, binaryOverride),
        queryFn: async ({ signal }: { signal: AbortSignal }) => {
          if (initial?.data.instance_id) {
            const verified = await validatedProviderProbe(initial, () =>
              probeProvider(requireClient(client), id, settings.data!, { discoverModels: false, probeVersion: false }),
            )
            if (verified) return verified
            if (signal.aborted) throw new Error('Probe cancelled')
          }
          const data = await probeProvider(requireClient(client), id, settings.data!)
          if (signal.aborted) return data
          writeProviderProbeCache(storage, address, id, binaryOverride, data)
          return data
        },
        enabled: active,
        staleTime: PROVIDER_PROBE_CACHE_STALE_TIME,
      }
    }),
  })
  return collectProviderQueries(queries)
}

export function useProviderDetections(enabled = true) {
  const { client, config, phase } = useDaemon()
  const settings = useDaemonSettings()
  const active = enabled && phase === 'connected' && Boolean(client && config && settings.data)
  const queries = useQueries({
    queries: PROVIDERS.map(({ id }) => {
      const binaryOverride = settings.data?.provider_binary_overrides?.[id] ?? null
      return {
        queryKey: daemonKeys.providerDetection(
          config?.address ?? 'disconnected',
          id,
          binaryOverride,
        ),
        queryFn: () =>
          probeProvider(requireClient(client), id, settings.data!, {
            discoverModels: false,
            probeVersion: false,
          }),
        enabled: active,
        staleTime: 60_000,
      }
    }),
  })
  return collectProviderQueries(queries)
}

export function useProviderInspect(
  provider: ProviderKind | null,
  projectRoot?: string | null,
) {
  const { client, config, phase } = useDaemon()
  const settings = useDaemonSettings()
  const binaryOverride = provider ? (settings.data?.provider_binary_overrides?.[provider] ?? null) : null
  return useQuery({
    queryKey: daemonKeys.providerInspect(
      config?.address ?? 'disconnected',
      provider ?? 'codex',
      projectRoot ?? null,
      binaryOverride,
    ),
    queryFn: () =>
      inspectProvider(requireClient(client), provider!, projectRoot ?? null, binaryOverride),
    enabled: phase === 'connected' && Boolean(client && config && provider && settings.data),
    staleTime: 30_000,
  })
}

export function useUsageHistory(
  window: Parameters<typeof loadUsageHistory>[1],
  projects: Parameters<typeof loadUsageHistory>[2],
) {
  const { client, config, phase } = useDaemon()
  const projectRootsKey = projects
    .map((p) => p.path)
    .slice()
    .sort()
    .join('\0')
  return useQuery({
    queryKey: daemonKeys.usage(config?.address ?? 'disconnected', window, projectRootsKey),
    queryFn: () => loadUsageHistory(requireClient(client), window, projects),
    enabled: phase === 'connected' && Boolean(client && config),
    staleTime: 120_000,
    placeholderData: (previous) => previous,
  })
}

function requireClient<T>(client: T | null): T {
  if (!client) throw new Error('launcher-daemon is disconnected')
  return client
}

function collectProviderQueries(
  queries: Array<{
    data?: ProviderProbeResult
    dataUpdatedAt: number
    error: unknown
    isFetching: boolean
    isPending: boolean
  }>,
) {
  const data: Partial<Record<ProviderKind, ProviderProbeResult>> = {}
  const states = {} as Record<ProviderKind, {
    dataUpdatedAt: number
    error: unknown
    isPending: boolean
  }>
  PROVIDERS.forEach(({ id }, index) => {
    const query = queries[index]!
    if (query.data) data[id] = query.data
    states[id] = {
      dataUpdatedAt: query.dataUpdatedAt,
      error: query.error,
      isPending: query.isPending,
    }
  })
  return {
    data,
    states,
    isFetching: queries.some((query) => query.isFetching),
    isPending: queries.some((query) => query.isPending),
  }
}
