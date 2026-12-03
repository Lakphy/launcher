import { useQuery, useQueryClient } from '@tanstack/react-query'
import {
  displayPlanBalanceLabel,
  displayPlanWindowLabel,
  formatPlanBalanceValue,
  formatSeriesValue,
  hasPlanQuota,
  prepareQuotaView,
  quotaPollIntervalSeconds,
  type BankedResets,
  type PlanUsage,
  type PreparedQuotaView,
  type ProviderKind,
  type QuotaAxis,
  type ResetGrant,
} from '@launcher/client'
import { useMemo, useState } from 'react'
import { ControlMenu } from '@/components/control-menu'
import { LauncherIcon, ProviderIcon, PROVIDERS } from '@/components/launcher-icon'
import { Button } from '@/components/ui/button'
import { Input } from '@/components/ui/input'
import { useDaemonSettings, useProviderProbes } from '@/hooks/use-daemon-data'
import { daemonKeys, fetchPlanUsage, loadQuotaHistory } from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { cn } from '@/lib/utils'

type QuotaRangeKey = '1h' | '6h' | '24h' | '7d' | 'custom'

const SERIES_COLORS = [
  '#466bce',
  '#168579',
  '#b0682c',
  '#865dba',
  '#b44f77',
  '#277a9a',
]

function formatLocalStamp(atSeconds: number, includeDate = true): string {
  const date = new Date(atSeconds * 1000)
  if (Number.isNaN(date.getTime())) return ''
  const pad = (n: number) => String(n).padStart(2, '0')
  const hm = `${pad(date.getHours())}:${pad(date.getMinutes())}`
  if (!includeDate) return hm
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${hm}`
}

function formatLocalFull(atSeconds: number): string {
  const date = new Date(atSeconds * 1000)
  if (Number.isNaN(date.getTime())) return ''
  const pad = (n: number) => String(n).padStart(2, '0')
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`
}

function parseCustomInput(value: string, end: boolean): number | null {
  const trimmed = value.trim()
  const dayMatch = /^(\d{4})-(\d{2})-(\d{2})$/.exec(trimmed)
  if (dayMatch) {
    const [, y, m, d] = dayMatch
    const date = new Date(Number(y), Number(m) - 1, Number(d), end ? 23 : 0, end ? 59 : 0, end ? 59 : 0)
    if (
      date.getFullYear() !== Number(y) ||
      date.getMonth() !== Number(m) - 1 ||
      date.getDate() !== Number(d)
    ) {
      return null
    }
    return Math.floor(date.getTime() / 1000)
  }
  const dtMatch = /^(\d{4})-(\d{2})-(\d{2})\s+(\d{2}):(\d{2})$/.exec(trimmed)
  if (!dtMatch) return null
  const [, y, m, d, hh, mm] = dtMatch
  const date = new Date(Number(y), Number(m) - 1, Number(d), Number(hh), Number(mm), end ? 59 : 0)
  if (
    date.getFullYear() !== Number(y) ||
    date.getMonth() !== Number(m) - 1 ||
    date.getDate() !== Number(d) ||
    date.getHours() !== Number(hh) ||
    date.getMinutes() !== Number(mm)
  ) {
    return null
  }
  return Math.floor(date.getTime() / 1000)
}

export function QuotaSettings() {
  const { t } = useI18n()
  const { client, config } = useDaemon()
  const queryClient = useQueryClient()
  const settings = useDaemonSettings()
  const probes = useProviderProbes()

  const disabledSet = useMemo(
    () => new Set(settings.data?.disabled_providers ?? []),
    [settings.data?.disabled_providers],
  )
  const enabledProviders = useMemo(
    () =>
      PROVIDERS.filter((item) => {
        if (disabledSet.has(item.id)) return false
        const probe = probes.data[item.id]
        return probe == null ? true : probe.installed
      }),
    [disabledSet, probes.data],
  )

  const [manualProvider, setManualProvider] = useState<ProviderKind | null>(null)
  const [rangeKey, setRangeKey] = useState<QuotaRangeKey>('7d')
  const [customBounds, setCustomBounds] = useState<[number, number] | null>(null)
  const [editingCustom, setEditingCustom] = useState(false)
  const [startInput, setStartInput] = useState('')
  const [endInput, setEndInput] = useState('')
  const [rangeInvalid, setRangeInvalid] = useState(false)
  const [refreshing, setRefreshing] = useState(false)

  const fallbackProvider = enabledProviders[0]?.id ?? null
  const activeCandidate =
    manualProvider && enabledProviders.some((p) => p.id === manualProvider)
      ? manualProvider
      : fallbackProvider

  const historyQuery = useQuery({
    queryKey: daemonKeys.quotaHistory(
      config?.address ?? 'disconnected',
      activeCandidate ?? 'codex',
    ),
    queryFn: () => loadQuotaHistory(client!, activeCandidate!),
    enabled: Boolean(client && config && activeCandidate),
  })

  const providersWithData = useMemo(() => {
    const list = historyQuery.data?.providersWithData
    if (!list) return null
    return new Set<ProviderKind>(list)
  }, [historyQuery.data?.providersWithData])

  const orderedProviders = useMemo(() => {
    if (!providersWithData) return enabledProviders
    return [
      ...enabledProviders.filter((p) => providersWithData.has(p.id)),
      ...enabledProviders.filter((p) => !providersWithData.has(p.id)),
    ]
  }, [enabledProviders, providersWithData])

  const selectedProvider =
    manualProvider && orderedProviders.some((p) => p.id === manualProvider)
      ? manualProvider
      : orderedProviders[0]?.id ?? null

  const activeHistoryQuery = useQuery({
    queryKey: daemonKeys.quotaHistory(
      config?.address ?? 'disconnected',
      selectedProvider ?? 'codex',
    ),
    queryFn: () => loadQuotaHistory(client!, selectedProvider!),
    enabled: Boolean(client && config && selectedProvider),
  })

  const activeProbe = selectedProvider ? probes.data[selectedProvider] : undefined
  const livePlanQuery = useQuery({
    queryKey: daemonKeys.planUsage(
      config?.address ?? 'disconnected',
      selectedProvider ?? 'codex',
    ),
    queryFn: () =>
      fetchPlanUsage(
        client!,
        selectedProvider!,
        settings.data!,
        activeProbe?.version ?? null,
        false,
      ),
    enabled: Boolean(client && config && settings.data && selectedProvider),
    staleTime: 30_000,
  })

  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1000))

  const [rangeStart, rangeEnd] = useMemo((): [number, number] => {
    if (rangeKey === 'custom' && customBounds) return customBounds
    const hours =
      rangeKey === '1h' ? 1 : rangeKey === '6h' ? 6 : rangeKey === '24h' ? 24 : 24 * 7
    return [nowSeconds - hours * 3600, nowSeconds]
  }, [customBounds, nowSeconds, rangeKey])

  const preparedView = useMemo<PreparedQuotaView | null>(() => {
    if (!selectedProvider || !activeHistoryQuery.data) return null
    return prepareQuotaView(
      activeHistoryQuery.data.samples,
      rangeStart,
      rangeEnd,
      quotaPollIntervalSeconds(selectedProvider),
      t,
    )
  }, [activeHistoryQuery.data, rangeEnd, rangeStart, selectedProvider, t])

  const handleRefresh = async () => {
    if (!client || !config || !settings.data || !selectedProvider || refreshing) return
    setRefreshing(true)
    try {
      const usage = await fetchPlanUsage(
        client,
        selectedProvider,
        settings.data,
        activeProbe?.version ?? null,
        true,
      )
      queryClient.setQueryData(
        daemonKeys.planUsage(config.address, selectedProvider),
        usage,
      )
      setNowSeconds(Math.floor(Date.now() / 1000))
      await queryClient.invalidateQueries({
        queryKey: daemonKeys.quotaHistoryRoot(config.address),
      })
    } finally {
      setRefreshing(false)
    }
  }

  const openCustomEditor = () => {
    setStartInput(formatLocalFull(rangeStart))
    setEndInput(formatLocalFull(rangeEnd))
    setRangeInvalid(false)
    setEditingCustom(true)
  }

  const applyCustomRange = () => {
    const start = parseCustomInput(startInput, false)
    const end = parseCustomInput(endInput, true)
    if (start == null || end == null || start >= end) {
      setRangeInvalid(true)
      return
    }
    setCustomBounds([start, end])
    setRangeKey('custom')
    setEditingCustom(false)
    setRangeInvalid(false)
  }

  const rangeLabel = (key: QuotaRangeKey) => {
    switch (key) {
      case '1h':
        return t('quota.last_hour')
      case '6h':
        return t('quota.last_hours', { count: 6 })
      case '24h':
        return t('quota.last_hours', { count: 24 })
      case '7d':
        return t('usage.last_7_days')
      case 'custom':
        return t('quota.custom_range')
    }
  }

  if (!selectedProvider) {
    return (
      <div className="mt-4 text-[13px] text-[var(--text-secondary)]">
        {t('models.no_providers_description')}
      </div>
    )
  }

  const selectedMeta = PROVIDERS.find((p) => p.id === selectedProvider)
  const planLabel = livePlanQuery.data?.planLabel
  const errorMessage =
    (livePlanQuery.error instanceof Error ? livePlanQuery.error.message : null) ??
    (activeHistoryQuery.error instanceof Error ? activeHistoryQuery.error.message : null)

  return (
    <div className="mt-3 flex flex-col gap-4 text-[12.5px] text-[var(--text-secondary)]">
      <div
        aria-label={t('settings.providers')}
        className="flex flex-wrap gap-1 border-b pb-2.5"
        role="tablist"
      >
        {orderedProviders.map((item) => {
          const selected = item.id === selectedProvider
          const noData = providersWithData != null && !providersWithData.has(item.id)
          return (
            <button
              aria-selected={selected}
              className={cn(
                'flex h-8 items-center gap-1.5 rounded-md border px-2.5 text-[12.5px] outline-none transition-colors hover:bg-accent focus-visible:ring-1 focus-visible:ring-ring',
                selected
                  ? 'border-[var(--border-strong)] bg-accent text-foreground'
                  : 'border-transparent',
                noData && !selected && 'text-[var(--text-tertiary)] opacity-75',
              )}
              key={item.id}
              role="tab"
              type="button"
              onClick={() => setManualProvider(item.id)}
            >
              <ProviderIcon className="size-3.5" provider={item.id} />
              <span>{item.shortName}</span>
              {noData && <span aria-hidden="true">–</span>}
            </button>
          )
        })}
      </div>

      <div className="flex flex-wrap items-center gap-2.5">
        <div className="flex min-w-0 flex-1 items-baseline gap-2">
          <h2 className="text-[17px] font-semibold text-foreground">
            {selectedMeta?.name ?? selectedProvider}
          </h2>
          {planLabel && (
            <span className="text-[12px] text-[var(--text-secondary)]">{planLabel}</span>
          )}
        </div>
        <ControlMenu
          align="right"
          items={[
            ...(['1h', '6h', '24h', '7d'] as const).map((key) => ({
              id: key,
              label: rangeLabel(key),
              selected: rangeKey === key,
              onSelect: () => {
                setEditingCustom(false)
                setRangeKey(key)
                setNowSeconds(Math.floor(Date.now() / 1000))
              },
            })),
            {
              id: 'custom',
              label: t('quota.custom_range'),
              selected: rangeKey === 'custom',
              onSelect: openCustomEditor,
            },
          ]}
          label={rangeLabel(rangeKey)}
          menuClassName="w-[152px]"
          placement="below"
          triggerClassName="h-7 w-[144px] max-w-none justify-between border bg-background px-2.5 text-[12px]"
        />
        <Button
          disabled={refreshing}
          size="sm"
          variant="outline"
          onClick={() => void handleRefresh()}
        >
          <LauncherIcon className={cn('size-3.5', refreshing && 'animate-spin')} name="rotateCw" />
          <span>{refreshing ? t('quota.refreshing') : t('common.refresh')}</span>
        </Button>
      </div>

      {editingCustom && (
        <div className="flex flex-wrap items-end gap-2.5 rounded-lg border bg-[var(--raised)] p-3">
          <label className="flex flex-col gap-1 text-[11.5px]">
            <span>{t('quota.range_start')}</span>
            <Input
              className="h-7 w-[170px] text-[12px]"
              value={startInput}
              onChange={(event) => setStartInput(event.target.value)}
            />
          </label>
          <label className="flex flex-col gap-1 text-[11.5px]">
            <span>{t('quota.range_end')}</span>
            <Input
              className="h-7 w-[170px] text-[12px]"
              value={endInput}
              onChange={(event) => setEndInput(event.target.value)}
            />
          </label>
          <Button size="sm" variant="outline" onClick={applyCustomRange}>
            {t('quota.apply')}
          </Button>
          {rangeInvalid && (
            <div className="w-full text-[11.5px] text-[var(--warning)]">
              {t('quota.invalid_range')}
            </div>
          )}
        </div>
      )}

      {errorMessage && (
        <div className="text-[12px] text-[var(--warning)]">{errorMessage}</div>
      )}

      {!activeHistoryQuery.data ? (
        <div>{t('quota.loading')}</div>
      ) : preparedView && preparedView.observations.length > 0 ? (
        <QuotaChartCard t={t} view={preparedView} />
      ) : preparedView?.anchor ? (
        <AnchorSummaryCard anchor={preparedView.anchor} t={t} />
      ) : livePlanQuery.data && hasPlanQuota(livePlanQuery.data) ? (
        <AnchorSummaryCard
          anchor={{ at: nowSeconds, usage: livePlanQuery.data }}
          t={t}
        />
      ) : (
        <div>{t('quota.empty')}</div>
      )}

      {preparedView?.resets && preparedView.resets.items.length > 0 && (
        <div className="flex flex-col gap-3">
          {preparedView.resets.items.map((reset) => (
            <BankedResetsSection
              at={preparedView.resets!.at}
              key={`${reset.source}-${reset.count}`}
              reset={reset}
              t={t}
            />
          ))}
        </div>
      )}

      <div className="text-[11.5px] text-[var(--text-tertiary)]">{t('quota.cadence')}</div>
    </div>
  )
}

function QuotaChartCard({
  view,
  t,
}: {
  view: PreparedQuotaView
  t: (key: string, params?: Record<string, string | number>) => string
}) {
  const [hoveredAt, setHoveredAt] = useState<number | null>(null)
  const width = 760
  const height = 240
  const padLeft = 46
  const padRight = view.axes.length > 1 ? 56 : 16
  const padTop = 16
  const padBottom = 26
  const plotW = width - padLeft - padRight
  const plotH = height - padTop - padBottom
  const span = Math.max(1, view.end - view.start)

  const xFor = (at: number) => padLeft + ((at - view.start) / span) * plotW
  const yFor = (axis: QuotaAxis, value: number) => {
    const frac = (value - axis.min) / Math.max(1e-9, axis.max - axis.min)
    return padTop + (1 - frac) * plotH
  }

  const hoveredObs = hoveredAt == null
    ? null
    : view.observations.find((o) => o.at === hoveredAt) ?? null

  const timeTicks = [0, 0.25, 0.5, 0.75, 1].map((f) => {
    const at = Math.round(view.start + span * f)
    return {
      at,
      x: xFor(at),
      label: formatLocalStamp(at, span >= 86400),
    }
  })

  const formatAxisTick = (axis: QuotaAxis, step: number) => {
    const value = axis.min + ((axis.max - axis.min) * step) / 4
    if (!axis.currency) return `${value.toFixed(0)}%`
    return `${value.toFixed(value >= 100 ? 0 : 2)}${step === 4 ? ` ${axis.currency}` : ''}`
  }

  return (
    <div className="flex flex-col gap-3 rounded-xl border bg-[var(--raised)] p-4">
      <div className="flex flex-wrap gap-x-6 gap-y-3 border-b pb-3.5">
        {view.series.map((series) => {
          const latest = series.points[series.points.length - 1]
          if (!latest) return null
          const color = SERIES_COLORS[series.styleIndex % SERIES_COLORS.length]!
          return (
            <div className="flex flex-col gap-1" key={series.id}>
              <div className="flex items-center gap-1.5 text-[12px]">
                <span
                  aria-hidden="true"
                  className="inline-block size-2 rounded-full"
                  style={{ backgroundColor: color }}
                />
                <span>{series.label}</span>
              </div>
              <div className="text-[20px] font-semibold tabular-nums text-foreground">
                {formatSeriesValue(series, latest.value)}
              </div>
              <div className="text-[11px] text-[var(--text-tertiary)]">
                {t('quota.measured', { time: formatLocalStamp(latest.at) })}
              </div>
            </div>
          )
        })}
      </div>

      <div className="relative w-full">
        <svg
          aria-label={t('settings.quota')}
          className="h-[240px] w-full select-none overflow-visible"
          role="img"
          viewBox={`0 0 ${width} ${height}`}
          onMouseLeave={() => setHoveredAt(null)}
          onMouseMove={(event) => {
            const rect = event.currentTarget.getBoundingClientRect()
            const relX = ((event.clientX - rect.left) / Math.max(1, rect.width)) * width
            let closest: number | null = null
            let bestDist = 18
            for (const obs of view.observations) {
              const dist = Math.abs(xFor(obs.at) - relX)
              if (dist < bestDist) {
                bestDist = dist
                closest = obs.at
              }
            }
            setHoveredAt(closest)
          }}
        >
          {[0, 1, 2, 3, 4].map((step) => {
            const y = padTop + ((4 - step) / 4) * plotH
            return (
              <g key={step}>
                <line
                  stroke="var(--border)"
                  strokeWidth="1"
                  x1={padLeft}
                  x2={padLeft + plotW}
                  y1={y}
                  y2={y}
                />
                {view.axes[0] && (
                  <text
                    className="fill-[var(--text-tertiary)] text-[10px] tabular-nums"
                    dominantBaseline="middle"
                    textAnchor="end"
                    x={padLeft - 6}
                    y={y}
                  >
                    {formatAxisTick(view.axes[0], step)}
                  </text>
                )}
                {view.axes[1] && (
                  <text
                    className="fill-[var(--text-tertiary)] text-[10px] tabular-nums"
                    dominantBaseline="middle"
                    textAnchor="start"
                    x={padLeft + plotW + 6}
                    y={y}
                  >
                    {formatAxisTick(view.axes[1], step)}
                  </text>
                )}
              </g>
            )
          })}

          {timeTicks.map((tick) => (
            <text
              className="fill-[var(--text-tertiary)] text-[10px] tabular-nums"
              key={tick.at}
              textAnchor="middle"
              x={tick.x}
              y={height - 6}
            >
              {tick.label}
            </text>
          ))}

          {view.series.map((series) => {
            const axis = view.axes[series.axis]!
            const color = SERIES_COLORS[series.styleIndex % SERIES_COLORS.length]!
            const solidSegments: string[] = []
            const gapSegments: Array<[number, number, number, number]> = []
            const isolatedDots: Array<[number, number]> = []

            let run: Array<[number, number]> = []
            const flush = () => {
              if (run.length === 1) {
                isolatedDots.push(run[0]!)
              } else if (run.length > 1) {
                solidSegments.push(
                  run.map(([x, y], idx) => `${idx === 0 ? 'M' : 'L'}${x.toFixed(1)},${y.toFixed(1)}`).join(' '),
                )
              }
              run = []
            }

            let prevCoord: [number, number] | null = null
            for (const pt of series.points) {
              const coord: [number, number] = [xFor(pt.at), yFor(axis, pt.value)]
              if (pt.gap && prevCoord) {
                flush()
                gapSegments.push([prevCoord[0], prevCoord[1], coord[0], coord[1]])
              }
              run.push(coord)
              prevCoord = coord
            }
            flush()

            return (
              <g key={series.id}>
                {gapSegments.map(([x1, y1, x2, y2], idx) => (
                  <line
                    key={`gap-${idx}`}
                    opacity={0.65}
                    stroke={color}
                    strokeDasharray="4 4"
                    strokeWidth="1.5"
                    x1={x1}
                    x2={x2}
                    y1={y1}
                    y2={y2}
                  />
                ))}
                {solidSegments.map((d, idx) => (
                  <path
                    d={d}
                    fill="none"
                    key={`seg-${idx}`}
                    stroke={color}
                    strokeLinecap="round"
                    strokeLinejoin="round"
                    strokeWidth="2.2"
                  />
                ))}
                {isolatedDots.map(([cx, cy], idx) => (
                  <circle cx={cx} cy={cy} fill={color} key={`dot-${idx}`} r={3.5} />
                ))}
              </g>
            )
          })}

          {hoveredObs && (
            <g>
              <line
                stroke="var(--text-tertiary)"
                strokeOpacity={0.5}
                strokeWidth="1"
                x1={xFor(hoveredObs.at)}
                x2={xFor(hoveredObs.at)}
                y1={padTop}
                y2={padTop + plotH}
              />
              {hoveredObs.values.map(({ seriesIndex, value }) => {
                const series = view.series[seriesIndex]!
                const axis = view.axes[series.axis]!
                const color = SERIES_COLORS[series.styleIndex % SERIES_COLORS.length]!
                return (
                  <circle
                    cx={xFor(hoveredObs.at)}
                    cy={yFor(axis, value)}
                    fill={color}
                    key={series.id}
                    r={4}
                    stroke="var(--background)"
                    strokeWidth="1.5"
                  />
                )
              })}
            </g>
          )}
        </svg>

        {hoveredObs && (
          <div className="pointer-events-none absolute right-2 top-2 rounded-lg border bg-popover px-3 py-2 text-[11.5px] shadow-md">
            <div className="mb-1 text-[var(--text-secondary)]">
              {t('quota.measured', { time: formatLocalFull(hoveredObs.at) })}
            </div>
            <div className="flex flex-col gap-1">
              {hoveredObs.values.map(({ seriesIndex, value }) => {
                const series = view.series[seriesIndex]!
                const color = SERIES_COLORS[series.styleIndex % SERIES_COLORS.length]!
                return (
                  <div className="flex items-center justify-between gap-4" key={series.id}>
                    <span className="flex items-center gap-1.5">
                      <span
                        className="inline-block size-2 rounded-full"
                        style={{ backgroundColor: color }}
                      />
                      <span>{series.label}</span>
                    </span>
                    <span className="font-semibold tabular-nums text-foreground">
                      {formatSeriesValue(series, value)}
                    </span>
                  </div>
                )
              })}
            </div>
          </div>
        )}
      </div>

      <div className="text-[11px] text-[var(--text-tertiary)]">{t('quota.legend')}</div>
    </div>
  )
}

function AnchorSummaryCard({
  anchor,
  t,
}: {
  anchor: { at: number; usage: PlanUsage }
  t: (key: string, params?: Record<string, string | number>) => string
}) {
  return (
    <div className="flex flex-col gap-3 rounded-xl border bg-[var(--raised)] p-4">
      <div className="text-[12px] text-[var(--text-secondary)]">
        {t('quota.last_observed', { time: formatLocalFull(anchor.at) })}
      </div>
      <div className="flex flex-wrap gap-x-6 gap-y-3">
        {anchor.usage.windows.map((lane) => (
          <div
            className="flex flex-col gap-0.5"
            key={lane.id || lane.label}
          >
            <div className="text-[12px]">{displayPlanWindowLabel(lane, t)}</div>
            <div className="text-[20px] font-semibold tabular-nums text-foreground">
              {Math.max(0, Math.min(100, 100 - lane.percent)).toFixed(0)}%
            </div>
          </div>
        ))}
        {(anchor.usage.balances ?? []).map((balance) => (
          <div
            className="flex flex-col gap-0.5"
            key={`${balance.currency}:${balance.label}`}
          >
            <div className="text-[12px]">{displayPlanBalanceLabel(balance, t)}</div>
            <div className="text-[20px] font-semibold tabular-nums text-foreground">
              {formatPlanBalanceValue(balance, t)}
            </div>
          </div>
        ))}
      </div>
      {(anchor.usage.bankedResets ?? []).map((reset) => (
        <BankedResetsSection
          at={anchor.at}
          key={`anchor-reset:${reset.source}`}
          reset={reset}
          t={t}
        />
      ))}
    </div>
  )
}

function BankedResetsSection({
  at,
  reset,
  t,
}: {
  at: number
  reset: BankedResets
  t: (key: string, params?: Record<string, string | number>) => string
}) {
  const grants = reset.grants ?? []
  const listed = grants.reduce((sum, g) => sum + g.count, 0)
  return (
    <div className="flex flex-col gap-2">
      <div className="flex flex-wrap items-center gap-2.5">
        <span className="font-semibold text-foreground">
          {t('quota.banked', { provider: reset.source, count: reset.count })}
        </span>
        {reset.usableNow != null && (
          <span>{t('quota.usable_now', { count: reset.usableNow })}</span>
        )}
        <span className="text-[var(--text-tertiary)]">
          {t('quota.measured', { time: formatLocalStamp(at) })}
        </span>
      </div>
      {reset.count > 0 && (
        <div className="flex flex-col gap-2">
          {grants.map((grant, index) => (
            <ResetGrantRow grant={grant} key={index} t={t} />
          ))}
          {listed < reset.count && (
            <div className="text-[11.5px] text-[var(--text-tertiary)]">
              {t('quota.grants_missing', { count: reset.count - listed })}
            </div>
          )}
        </div>
      )}
    </div>
  )
}

function ResetGrantRow({
  grant,
  t,
}: {
  grant: ResetGrant
  t: (key: string, params?: Record<string, string | number>) => string
}) {
  const name = grant.title || t('quota.reset_grant')
  return (
    <div className="flex flex-col gap-1 border-l border-[var(--border-strong)] pl-2.5">
      <div className="font-semibold text-foreground">
        {grant.count > 1 ? `${name} × ${grant.count}` : name}
      </div>
      {grant.description && <div>{grant.description}</div>}
      <div className="flex flex-wrap gap-x-4 gap-y-1 text-[11.5px] text-[var(--text-tertiary)]">
        {grant.grantedAt != null && (
          <span>{t('quota.granted_at', { time: formatLocalFull(grant.grantedAt) })}</span>
        )}
        {grant.startsAt != null && (
          <span>{t('quota.starts_at', { time: formatLocalFull(grant.startsAt) })}</span>
        )}
        <span>
          {grant.expiresAt != null
            ? t('quota.expires_at', { time: formatLocalFull(grant.expiresAt) })
            : t('quota.expiry_unspecified')}
        </span>
      </div>
    </div>
  )
}
