import * as stylex from '@stylexjs/stylex'
import type { DaemonSettings, ProviderKind, ProviderProbe } from '@launcher/client'
import { useQueryClient } from '@tanstack/react-query'
import { toast } from '@ui-sdk/react/toast'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Virtuoso } from 'react-virtuoso'
import {
  daemonKeys,
  refreshProviderModels,
  updateProviderClient,
} from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useRuntime } from '@/lib/runtime-context'
import {
  isFavoriteModel,
  toggleFavoriteModel,
  useFavoriteModels,
} from '@/lib/favorite-models'
import { useI18n } from '@/lib/i18n'
import {
  nextModelPickerHighlight,
} from '@/lib/model-picker-presentation'
import {
  browserProviderProbeStorage,
  writeProviderProbeCache,
} from '@/lib/provider-probe-cache'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon, providerMeta, PROVIDERS } from './launcher-icon'
import { Button, FloatingPopover, IconButton, MenuChip, TextField } from './primitives'

type ProviderProbeWithVersion = ProviderProbe & { version: string | null }

const styles = stylex.create({
  popover: {
    width: 'min(420px, calc(100vw - 16px))',
    height: 390,
    display: 'flex',
    flexDirection: 'row',
    overflow: 'hidden',
  },
  rail: {
    width: 46,
    flexShrink: 0,
    backgroundColor: colors.inset,
    borderRightWidth: 1,
    borderRightStyle: 'solid',
    borderRightColor: colors.border,
    paddingBlock: 6,
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    gap: 4,
    overflowY: 'auto',
  },
  railBtn: {
    width: 32,
    height: 32,
    borderRadius: radii.sm,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    color: colors.textTertiary,
    cursor: 'pointer',
    outline: 'none',
    transitionProperty: 'background-color, color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.93)',
    },
    ':disabled': {
      opacity: 0.35,
      cursor: 'not-allowed',
      transform: 'none',
    },
  },
  railBtnActive: {
    backgroundColor: colors.overlayStrong,
    color: colors.text,
  },
  main: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
  },
  searchBar: {
    height: 44,
    paddingInline: 8,
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    flexShrink: 0,
  },
  listWrap: {
    flex: 1,
    minHeight: 0,
    paddingBlock: 4,
  },
  row: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    height: 36,
    marginInline: 6,
    paddingInline: 8,
    borderRadius: radii.sm,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    width: 'calc(100% - 12px)',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  rowActive: {
    backgroundColor: colors.overlayStrong,
  },
  rowLabel: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.body,
    color: colors.text,
  },
  rowSub: {
    fontSize: fonts.caption,
    color: colors.textTertiary,
    flexShrink: 0,
  },
  empty: {
    padding: 20,
    textAlign: 'center',
    fontSize: fonts.subhead,
    color: colors.textGhost,
  },
  footer: {
    height: 36,
    paddingInline: 10,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.caption,
    color: colors.textTertiary,
    flexShrink: 0,
  },
  chipText: {
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    maxWidth: 180,
  },
})

export function ModelPicker({
  open,
  onOpenChange,
  provider,
  modelId,
  providerLocked,
  disabled = false,
  settings,
  probes,
  onSelect,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  provider: ProviderKind
  modelId: string | null
  providerLocked: boolean
  disabled?: boolean
  settings: DaemonSettings | undefined
  probes: Partial<Record<ProviderKind, ProviderProbeWithVersion>>
  onSelect: (provider: ProviderKind, modelId: string | null) => void
}) {
  const { t } = useI18n()
  const { client, config } = useDaemon()
  const { restartProvider, restartingProviders } = useRuntime()
  const queryClient = useQueryClient()
  const [tabState, setTabState] = useState<{ base: ProviderKind; value: 'favorites' | ProviderKind }>({
    base: provider,
    value: provider,
  })
  const tab = tabState.base === provider ? tabState.value : provider
  const setTab = (value: 'favorites' | ProviderKind) => setTabState({ base: provider, value })
  const [query, setQuery] = useState('')
  const [highlightedIdx, setHighlightedIdx] = useState<number | null>(null)
  const favorites = useFavoriteModels()
  const [refreshing, setRefreshing] = useState(false)
  const [updating, setUpdating] = useState(false)
  const inputRef = useRef<HTMLInputElement>(null)

  const handleOpenChange = (nextOpen: boolean) => {
    if (disabled && nextOpen) return
    if (nextOpen) {
      setTabState({ base: provider, value: provider })
      setQuery('')
      setHighlightedIdx(null)
    }
    onOpenChange(nextOpen)
  }

  useEffect(() => {
    if (!open) return
    const timer = window.setTimeout(() => inputRef.current?.focus(), 0)
    return () => window.clearTimeout(timer)
  }, [open])

  const enabledProviders = useMemo(() => {
    const disabled = settings?.disabled_providers ?? []
    return PROVIDERS.map((p) => p.id).filter((id) => {
      if (id === provider) return true
      if (disabled.includes(id)) return false
      const probe = probes[id]
      return probe ? probe.installed : false
    })
  }, [settings, provider, probes])

  const rows = useMemo(() => {
    const tokens = query
      .trim()
      .toLowerCase()
      .split(/\s+/)
      .filter(Boolean)
    const matchesTokens = (haystack: string) => tokens.every((tok) => haystack.includes(tok))
    const out: Array<{ provider: ProviderKind; id: string; label: string; isDefault?: boolean }> =
      []
    if (tab === 'favorites' && tokens.length === 0) {
      const disabled = new Set(settings?.disabled_providers ?? [])
      for (const fav of favorites) {
        if (providerLocked && fav.provider !== provider) continue
        if (disabled.has(fav.provider)) continue
        const probe = probes[fav.provider]
        if (!probe?.installed) continue
        const found = probe.models.find((m) => m.id === fav.modelId)
        if (!found) continue
        out.push({
          provider: fav.provider,
          id: fav.modelId,
          label: found.sub_provider ? `${found.name} · ${found.sub_provider}` : found.name,
          isDefault: found.is_default,
        })
      }
      return out
    }
    const targetProviders =
      tokens.length > 0 && !providerLocked
        ? enabledProviders
        : [tab === 'favorites' ? provider : tab]
    for (const pKind of targetProviders) {
      const probe = probes[pKind]
      const models = probe?.models ?? []
      const pName = PROVIDERS.find((p) => p.id === pKind)?.name ?? pKind
      for (const model of models) {
        const hay = `${model.name} ${model.id} ${model.sub_provider ?? ''} ${pName}`.toLowerCase()
        if (!matchesTokens(hay)) continue
        out.push({
          provider: pKind,
          id: model.id,
          label: model.sub_provider ? `${model.name} · ${model.sub_provider}` : model.name,
          isDefault: model.is_default,
        })
      }
    }
    return out
  }, [
    tab,
    favorites,
    probes,
    query,
    providerLocked,
    provider,
    enabledProviders,
    settings?.disabled_providers,
  ])

  const activeProvider: ProviderKind = tab === 'favorites' ? provider : tab
  const activeProbe = probes[activeProvider]
  const restarting = restartingProviders.has(activeProvider)
  const currentModelLabel = useMemo(() => {
    const probe = probes[provider]
    const defaultModel = probe?.models.find((m) => m.is_default)
    const found = modelId
      ? probe?.models.find((m) => m.id === modelId)
      : defaultModel
    return found?.name ?? modelId ?? providerMeta(provider).shortName
  }, [probes, provider, modelId])

  function toggleFavorite(targetProvider: ProviderKind, targetModel: string) {
    toggleFavoriteModel(targetProvider, targetModel)
  }

  async function handleRefresh() {
    if (!client || !config || refreshing) return
    setRefreshing(true)
    try {
      const binaryOverride = settings?.provider_binary_overrides?.[activeProvider] ?? null
      const fresh = await refreshProviderModels(client, activeProvider, binaryOverride)
      queryClient.setQueryData(
        daemonKeys.provider(config.address, activeProvider, binaryOverride),
        fresh,
      )
      writeProviderProbeCache(
        browserProviderProbeStorage(),
        config.address,
        activeProvider,
        binaryOverride,
        fresh,
      )
      toast.success(t('providers.models_refreshed'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setRefreshing(false)
    }
  }

  async function handleUpdateCli() {
    if (!client || !config || !activeProbe?.path || updating) return
    setUpdating(true)
    try {
      const fresh = await updateProviderClient(client, activeProvider, activeProbe.path)
      const binaryOverride = settings?.provider_binary_overrides?.[activeProvider] ?? null
      queryClient.setQueryData(
        daemonKeys.provider(config.address, activeProvider, binaryOverride),
        fresh,
      )
      writeProviderProbeCache(
        browserProviderProbeStorage(),
        config.address,
        activeProvider,
        binaryOverride,
        fresh,
      )
      toast.success(t('providers.updated'))
    } catch (cause) {
      toast.error(cause instanceof Error ? cause.message : String(cause))
    } finally {
      setUpdating(false)
    }
  }

  const railTabs = useMemo<Array<'favorites' | ProviderKind>>(
    () => ['favorites', ...enabledProviders.filter((id) => !providerLocked || id === provider)],
    [enabledProviders, providerLocked, provider],
  )

  const activeRowIndex = useMemo(() => {
    if (rows.length === 0) return -1
    if (highlightedIdx !== null && highlightedIdx >= 0 && highlightedIdx < rows.length) {
      return highlightedIdx
    }
    const found = rows.findIndex(
      (r) => r.provider === provider && (r.id === modelId || (!modelId && r.isDefault)),
    )
    return found >= 0 ? found : 0
  }, [rows, highlightedIdx, provider, modelId])

  const isGlobalSearch = query.trim().length > 0 && !providerLocked

  return (
    <FloatingPopover
      open={open && !disabled}
      onOpenChange={handleOpenChange}
      side="top"
      align="start"
      radius="lg"
      xstyle={styles.popover}
      trigger={
        <MenuChip active={open && !disabled} disabled={disabled} aria-label={t('composer.choose_model')}>
          <ProviderIcon provider={provider} size="sm" />
          <span {...stylex.props(styles.chipText)}>{currentModelLabel}</span>
          <LauncherIcon name="chevronDown" size="xs" />
        </MenuChip>
      }
    >
      <div {...stylex.props(styles.rail)}>
        <button
          type="button"
          title={t('models.favorites')}
          aria-label={t('models.favorites')}
          onClick={() => {
            setTab('favorites')
            setQuery('')
            setHighlightedIdx(null)
          }}
          {...stylex.props(styles.railBtn, tab === 'favorites' && styles.railBtnActive)}
        >
          <LauncherIcon name="star" size="sm" />
        </button>
        {enabledProviders.map((kind) => {
          const itemDisabled = providerLocked && kind !== provider
          return (
            <button
              key={kind}
              type="button"
              disabled={itemDisabled}
              title={providerMeta(kind).name}
              aria-label={providerMeta(kind).name}
              onClick={() => {
                setTab(kind)
                setQuery('')
                setHighlightedIdx(null)
              }}
              {...stylex.props(styles.railBtn, tab === kind && styles.railBtnActive)}
            >
              <ProviderIcon provider={kind} size="md" />
            </button>
          )
        })}
      </div>

      <div {...stylex.props(styles.main)}>
        <div {...stylex.props(styles.searchBar)}>
          <TextField
            ref={inputRef}
            size="compact"
            leadingIcon="search"
            value={query}
            onChange={(e) => {
              setQuery(e.target.value)
              setHighlightedIdx(0)
            }}
            onKeyDown={(e) => {
              if ((e.metaKey || e.ctrlKey) && e.shiftKey && e.key.toLowerCase() === 'r'
                && activeProbe?.path && tab !== 'favorites' && !isGlobalSearch) {
                e.preventDefault()
                if (!refreshing && !updating && !restarting) void restartProvider(activeProvider)
              } else if (e.key === 'ArrowDown' && rows.length > 0) {
                e.preventDefault()
                setHighlightedIdx(nextModelPickerHighlight(activeRowIndex, rows.length, 'next'))
              } else if (e.key === 'ArrowUp' && rows.length > 0) {
                e.preventDefault()
                setHighlightedIdx(
                  nextModelPickerHighlight(activeRowIndex, rows.length, 'previous'),
                )
              } else if (e.key === 'Enter' && activeRowIndex >= 0 && rows[activeRowIndex]) {
                e.preventDefault()
                const chosen = rows[activeRowIndex]!
                onSelect(chosen.provider, chosen.id)
                onOpenChange(false)
              } else if (e.key === 'Tab' && railTabs.length > 1) {
                e.preventDefault()
                const cur = railTabs.indexOf(tab)
                const next =
                  (cur + (e.shiftKey ? -1 : 1) + railTabs.length) % railTabs.length
                setTab(railTabs[next]!)
                setQuery('')
                setHighlightedIdx(null)
              }
            }}
            placeholder={t('models.search_placeholder')}
          />
          <IconButton
            icon="rotateCw"
            size="sm"
            spin={refreshing}
            disabled={restarting || refreshing || updating}
            aria-label={t('actions.refresh')}
            onClick={() => void handleRefresh()}
          />
        </div>

        <div {...stylex.props(styles.listWrap)}>
          {rows.length === 0 ? (
            <div {...stylex.props(styles.empty)}>
              {tab === 'favorites' && !query.trim()
                ? t('models.favorite_hint')
                : t('models.none_found')}
            </div>
          ) : (
            <Virtuoso
              style={{ height: '100%' }}
              data={rows}
              itemContent={(idx, row) => {
                const isSelected =
                  row.provider === provider &&
                  (row.id === modelId || (!modelId && row.isDefault))
                const isHighlighted = idx === activeRowIndex
                const isFav = isFavoriteModel(favorites, row.provider, row.id)
                return (
                  <div
                    role="button"
                    tabIndex={0}
                    onMouseEnter={() => setHighlightedIdx(idx)}
                    onClick={() => {
                      onSelect(row.provider, row.id)
                      onOpenChange(false)
                    }}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault()
                        onSelect(row.provider, row.id)
                        onOpenChange(false)
                      }
                    }}
                    {...stylex.props(
                      styles.row,
                      (isSelected || isHighlighted) && styles.rowActive,
                    )}
                  >
                    {tab === 'favorites' || isGlobalSearch ? (
                      <ProviderIcon provider={row.provider} size="sm" />
                    ) : null}
                    <span {...stylex.props(styles.rowLabel)}>{row.label}</span>
                    {isSelected ? <LauncherIcon name="check" size="xs" /> : null}
                    <IconButton
                      icon={isFav ? 'starFilled' : 'star'}
                      size="xs"
                      aria-label={
                        isFav
                          ? t('provider_page.unfavorite_model')
                          : t('provider_page.favorite_model')
                      }
                      onClick={(e) => {
                        e.stopPropagation()
                        toggleFavorite(row.provider, row.id)
                      }}
                    />
                  </div>
                )
              }}
            />
          )}
        </div>

        <div {...stylex.props(styles.footer)}>
          <span {...stylex.props(styles.chipText)}>
            {providerMeta(activeProvider).shortName}
            {activeProbe?.version ? ` · v${activeProbe.version}` : ''}
          </span>
          {activeProbe?.path && tab !== 'favorites' && !isGlobalSearch ? (
            <Button
              variant="ghost"
              size="sm"
              disabled={updating || refreshing || restarting}
              onClick={() => void restartProvider(activeProvider)}
            >
              {t(restarting ? 'models.restarting' : 'models.restart')}
            </Button>
          ) : null}
          {activeProbe?.path ? (
            <Button
              variant="ghost"
              size="sm"
              disabled={updating || refreshing || restarting}
              onClick={() => void handleUpdateCli()}
            >
              {updating ? <LauncherIcon name="loaderCircle" size="xs" spin /> : null}
              <span>{t('providers.update_cli')}</span>
            </Button>
          ) : null}
        </div>
      </div>
    </FloatingPopover>
  )
}
