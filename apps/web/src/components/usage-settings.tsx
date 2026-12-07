import * as stylex from '@stylexjs/stylex'
import { toast } from '@ui-sdk/react/toast'
import type {
  DaySlice,
  MonthSlice,
  Project,
  ProjectSlice,
  ProviderDay,
  ProviderKind,
  UsageHistory,
  UsageProvider,
  UsageWindow,
} from '@launcher/client'
import {
  USAGE_PROVIDERS,
  daysInMonth,
  enumerateDays,
  enumerateMonths,
  firstOfMonth,
  formatCount,
  formatDayShort,
  formatMonth,
  formatMonthShort,
  formatPercent,
  formatTokensCompact,
  formatUsd,
  niceScale,
  providerDay,
  smoothCurve,
  usageProviderForKind,
  usageProviderLabel,
  usageTopModelsLabel,
  usageWindowBounds,
} from '@launcher/client/usage'
import { useEffect, useMemo, useRef, useState } from 'react'
import { Virtuoso } from 'react-virtuoso'
import { useUsageHistory } from '@/hooks/use-daemon-data'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon } from './launcher-icon'
import {
  ActionMenu,
  Button,
  FloatingPopover,
  HintTooltip,
  IconButton,
  MenuChip,
  Segmented,
  Skeleton,
  TextField,
} from './primitives'

type UsageViewMode = 'daily' | 'monthly' | 'projects'
type UsageMetric = 'cost' | 'tokens'
type UsageBreakdown = 'model' | 'day'

const WINDOW_CHOICES: readonly UsageWindow[] = [
  { trailingDays: 7 },
  { trailingDays: 30 },
  { trailingDays: 90 },
  'thisMonth',
  'lastMonth',
]

const MONTHLY_WINDOW: UsageWindow = { months: 12 }
const CHART_HEIGHT = 236
const CHART_PLOT_TOP = 12
const CHART_GUTTER = 56
const CHART_TICKS = 4

const styles = stylex.create({
  page: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 24,
    display: 'flex',
    justifyContent: 'center',
  },
  pageFill: {
    overflowY: 'hidden',
  },
  inner: {
    width: '100%',
    maxWidth: 1024,
    display: 'flex',
    flexDirection: 'column',
  },
  innerFill: {
    flex: 1,
    minHeight: 0,
  },
  topBar: {
    marginTop: 4,
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    flexWrap: 'wrap',
  },
  rangeLabel: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textSecondary,
  },
  controls: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 8,
    flexWrap: 'wrap',
  },
  noticeBox: {
    marginTop: 14,
    paddingBlock: 8,
    paddingInline: 12,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    display: 'flex',
    flexDirection: 'column',
    gap: 3,
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
  errorCard: {
    marginTop: 20,
    paddingBlock: 14,
    paddingInline: 16,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  dailyHero: {
    marginTop: 20,
    display: 'flex',
    alignItems: 'flex-start',
    gap: 28,
    flexWrap: 'wrap',
  },
  summaryCol: {
    width: 300,
    flexShrink: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 18,
  },
  headlineBlock: {
    display: 'flex',
    flexDirection: 'column',
    gap: 3,
  },
  kicker: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
    letterSpacing: '0.02em',
  },
  heroNumber: {
    fontSize: fonts.display,
    lineHeight: 1.15,
    fontWeight: 500,
    color: colors.text,
    letterSpacing: '-0.02em',
    fontVariantNumeric: 'tabular-nums',
  },
  caption: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  providerBar: {
    display: 'flex',
    flexDirection: 'column',
    gap: 6,
  },
  providerBarHead: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.subhead,
    color: colors.text,
  },
  providerBarName: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  tabular: {
    fontVariantNumeric: 'tabular-nums',
  },
  barTrack: {
    height: 4,
    width: '100%',
    borderRadius: radii.full,
    backgroundColor: colors.overlayStrong,
    overflow: 'hidden',
  },
  barFill: {
    height: '100%',
    borderRadius: radii.full,
    transitionProperty: 'width',
    transitionDuration: '200ms',
  },
  chartCol: {
    flex: 1,
    minWidth: 320,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  chartHeader: {
    display: 'flex',
    alignItems: 'center',
    gap: 12,
    flexWrap: 'wrap',
  },
  chartTitle: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontSize: fonts.subhead,
    fontWeight: 500,
    color: colors.text,
  },
  legend: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 14,
    flexWrap: 'wrap',
  },
  legendItem: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 5,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  plotRow: {
    display: 'flex',
    gap: 8,
  },
  yGutter: {
    position: 'relative',
    width: CHART_GUTTER,
    height: CHART_HEIGHT,
    flexShrink: 0,
  },
  yTick: {
    position: 'absolute',
    right: 0,
    fontSize: fonts.subhead,
    lineHeight: '14px',
    color: colors.textTertiary,
    fontVariantNumeric: 'tabular-nums',
    whiteSpace: 'nowrap',
  },
  plotBox: {
    position: 'relative',
    flex: 1,
    minWidth: 0,
    height: CHART_HEIGHT,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: 'transparent',
      ':focus-visible': colors.accent,
    },
    outline: 'none',
    cursor: 'crosshair',
  },
  xAxis: {
    paddingLeft: CHART_GUTTER + 8,
    display: 'flex',
    justifyContent: 'space-between',
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
  readout: {
    position: 'absolute',
    top: 8,
    minWidth: 176,
    maxWidth: 240,
    paddingBlock: 8,
    paddingInline: 10,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.composer,
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
    fontSize: fonts.subhead,
    pointerEvents: 'none',
    zIndex: 2,
  },
  readoutRow: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
    fontVariantNumeric: 'tabular-nums',
  },
  readoutTotal: {
    paddingTop: 4,
    marginTop: 2,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    fontWeight: 500,
    color: colors.text,
  },
  metricStrip: {
    marginTop: 24,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'grid',
    gridTemplateColumns: 'repeat(5, minmax(0, 1fr))',
  },
  metricCell: {
    paddingBlock: 11,
    paddingInline: 14,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
    minWidth: 0,
  },
  metricCellBorder: {
    borderLeftWidth: 1,
    borderLeftStyle: 'solid',
    borderLeftColor: colors.border,
  },
  metricValue: {
    fontSize: fonts.title,
    lineHeight: fonts.titleLine,
    color: colors.text,
    fontVariantNumeric: 'tabular-nums',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  metricSub: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  bottomRow: {
    marginTop: 24,
    display: 'flex',
    alignItems: 'flex-start',
    gap: 32,
    flexWrap: 'wrap',
  },
  breakdownCol: {
    flex: 1,
    minWidth: 320,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  breakdownHead: {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
  },
  sectionLabel: {
    fontSize: fonts.subhead,
    fontWeight: 500,
    color: colors.text,
  },
  tableHeadRow: {
    paddingBottom: 7,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 12,
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
  tableDataRow: {
    paddingBlock: 8,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 12,
    fontSize: fonts.subhead,
  },
  numCell: {
    flexShrink: 0,
    textAlign: 'right',
    fontVariantNumeric: 'tabular-nums',
  },
  qualityCol: {
    width: 240,
    flexShrink: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  qualityRow: {
    paddingBlock: 8,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 12,
    fontSize: fonts.subhead,
  },
  listCard: {
    marginTop: 20,
    flex: 1,
    minHeight: 340,
    paddingBottom: 8,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    display: 'flex',
    flexDirection: 'column',
    overflow: 'hidden',
  },
  listCardHead: {
    flexShrink: 0,
    paddingBlock: 13,
    paddingInline: 20,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 16,
  },
  listCardTitle: {
    fontSize: fonts.headline,
    fontWeight: 500,
    color: colors.text,
  },
  listCardTotal: {
    flexShrink: 0,
    fontSize: fonts.title,
    fontWeight: 500,
    color: colors.text,
    fontVariantNumeric: 'tabular-nums',
  },
  listBody: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    paddingInline: 20,
  },
  statementRow: {
    paddingBlock: 13,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    flexDirection: 'column',
  },
  statementRowLast: {
    borderBottomWidth: 0,
  },
  emptyMonthRow: {
    paddingBlock: 11,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'baseline',
    justifyContent: 'space-between',
    gap: 8,
    fontSize: fonts.subhead,
  },
  splitTrack: {
    height: 4,
    width: '100%',
    borderRadius: radii.full,
    backgroundColor: colors.overlay,
    overflow: 'hidden',
  },
  splitBar: {
    height: '100%',
    borderRadius: radii.full,
    overflow: 'hidden',
    display: 'flex',
  },
  providerValues: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 14,
    flexWrap: 'wrap',
  },
  modelsTrigger: {
    height: 24,
    maxWidth: 300,
    paddingInline: 6,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'transparent',
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    display: 'inline-flex',
    alignItems: 'center',
    gap: 5,
    fontSize: fonts.subhead,
    color: colors.textTertiary,
    cursor: 'pointer',
    transitionProperty: 'background-color, color',
    transitionDuration: '120ms',
  },
  modelsPopover: {
    width: 288,
    maxHeight: 320,
    overflowY: 'auto',
    paddingBlock: 6,
    paddingInline: 10,
    display: 'flex',
    flexDirection: 'column',
  },
  modelsPopoverHead: {
    paddingBottom: 6,
    fontSize: fonts.caption,
    fontWeight: 500,
    color: colors.textTertiary,
  },
  modelsPopoverRow: {
    minHeight: 34,
    paddingBlock: 6,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 14,
    fontSize: fonts.subhead,
  },
  emptyRow: {
    paddingBlock: 24,
    textAlign: 'center',
    fontSize: fonts.subhead,
    color: colors.textTertiary,
  },
  auditFooter: {
    marginTop: 18,
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    flexShrink: 0,
  },
  /* Single-provider Usage view (inside Provider Settings) */
  kpiGrid: {
    display: 'grid',
    gridTemplateColumns: 'repeat(auto-fit, minmax(180px, 1fr))',
    gap: 12,
  },
  sectionCard: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    padding: 16,
    display: 'flex',
    flexDirection: 'column',
    gap: 10,
  },
  kpiValue: {
    fontSize: fonts.pageTitle,
    lineHeight: fonts.pageTitleLine,
    fontWeight: 600,
    color: colors.text,
    fontVariantNumeric: 'tabular-nums',
  },
  singleBarsWrap: {
    height: 120,
    width: '100%',
    display: 'flex',
    alignItems: 'flex-end',
    gap: 2,
    marginTop: 4,
  },
  windowChip: {
    minWidth: 124,
    justifyContent: 'space-between',
  },
  singleBar: {
    flex: 1,
    minWidth: 2,
    borderTopLeftRadius: 2,
    borderTopRightRadius: 2,
    cursor: 'pointer',
    transitionProperty: 'opacity',
    transitionDuration: '120ms',
  },
})

function isMonthlyWindow(window: UsageWindow): boolean {
  return typeof window === 'object' && 'months' in window
}

function windowChoiceKey(window: UsageWindow): string {
  if (window === 'thisMonth') return 'thisMonth'
  if (window === 'lastMonth') return 'lastMonth'
  if ('trailingDays' in window) return `days:${window.trailingDays}`
  return `months:${window.months}`
}

function windowChoiceLabel(
  window: UsageWindow,
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  if (window === 'thisMonth') return t('usage.this_month')
  if (window === 'lastMonth') return t('usage.last_month')
  if ('trailingDays' in window) {
    if (window.trailingDays === 7) return t('usage.last_7_days')
    if (window.trailingDays === 30) return t('usage.last_30_days')
    if (window.trailingDays === 90) return t('usage.last_90_days')
  }
  return t('usage.custom')
}

function countNoun(
  count: number,
  noun: 'project' | 'session' | 'model' | 'active day',
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  const keys = {
    project: ['usage.project_one', 'usage.project_many'],
    session: ['usage.session_one', 'usage.session_many'],
    model: ['usage.model_one', 'usage.model_many'],
    'active day': ['usage.active_day_one', 'usage.active_day_many'],
  } as const
  const [singular, plural] = keys[noun]
  return t(count === 1 ? singular : plural, { count: formatCount(count) })
}

function usageProviderShade(provider: UsageProvider): string {
  switch (provider) {
    case 'claude':
      return 'var(--launcher-text, currentColor)'
    case 'antigravity':
      return 'var(--launcher-text-tertiary, currentColor)'
    case 'codex':
      return 'var(--launcher-text-ghost, currentColor)'
  }
}

function resolveProjectIdentity(
  project: ProjectSlice,
  knownProjects: Project[],
  t: (key: string, params?: Record<string, string | number>) => string,
  homeDir?: string | null,
): { name: string; pathCaption: string | null } {
  if (!project.path) {
    return { name: t('usage.other_sessions'), pathCaption: null }
  }
  const known = knownProjects.find((p) => p.path === project.path)
  const basename = project.path.split(/[\\/]/).filter(Boolean).at(-1) ?? project.path
  const name = known?.name?.trim() ? known.name : basename
  let shortened = project.path
  if (homeDir) {
    const cleanHome = homeDir.replace(/[\\/]+$/, '')
    if (shortened === cleanHome) {
      shortened = '~'
    } else if (shortened.startsWith(`${cleanHome}/`) || shortened.startsWith(`${cleanHome}\\`)) {
      shortened = `~${shortened.slice(cleanHome.length)}`
    }
  } else {
    shortened = project.path
      .replace(/^\/Users\/[^/]+(?=\/|$)/, '~')
      .replace(/^\/home\/[^/]+(?=\/|$)/, '~')
  }
  return { name, pathCaption: shortened }
}

function SplitProviderBar({
  length,
  byProvider,
  byCost,
}: {
  length: number
  byProvider: ProviderDay[]
  byCost: boolean
}) {
  const values = USAGE_PROVIDERS.map((p) => {
    const entry = providerDay(byProvider, p)
    return byCost ? entry.costUsd : entry.totalTokens
  })
  const sum = values.reduce((acc, v) => acc + v, 0)
  const widthPct = length > 0 ? Math.max(2, Math.min(100, length * 100)) : 0
  return (
    <div {...stylex.props(styles.splitTrack)}>
      <div {...stylex.props(styles.splitBar)} style={{ width: `${widthPct}%` }}>
        {sum > 0
          ? values.map((val, idx) =>
              val > 0 ? (
                <div
                  key={USAGE_PROVIDERS[idx]}
                  style={{
                    height: '100%',
                    width: `${(val / sum) * 100}%`,
                    backgroundColor: usageProviderShade(USAGE_PROVIDERS[idx]!),
                  }}
                />
              ) : null,
            )
          : null}
      </div>
    </div>
  )
}

function ProviderValueRow({
  byProvider,
  byCost,
}: {
  byProvider: ProviderDay[]
  byCost: boolean
}) {
  return (
    <div {...stylex.props(styles.providerValues)}>
      {USAGE_PROVIDERS.map((p) => {
        const entry = providerDay(byProvider, p)
        if (entry.totalTokens === 0 && entry.costUsd <= 0) return null
        return (
          <span
            key={p}
            style={{
              display: 'inline-flex',
              alignItems: 'center',
              gap: 5,
              fontSize: 'var(--launcher-font-subhead, 12px)',
              color: 'var(--launcher-text-secondary)',
              fontVariantNumeric: 'tabular-nums',
            }}
          >
            <span style={{ color: usageProviderShade(p), display: 'inline-flex' }}>
              <ProviderIcon provider={p} size="xs" />
            </span>
            <span>{byCost ? formatUsd(entry.costUsd) : formatTokensCompact(entry.totalTokens)}</span>
          </span>
        )
      })}
    </div>
  )
}

function TopModelsDropdown({
  topModels,
  totalCost,
}: {
  topModels: Array<[string, number]>
  totalCost: number
}) {
  const { t } = useI18n()
  const label = usageTopModelsLabel(topModels)
  if (!label) return null
  const header =
    totalCost > 0
      ? t('usage.models_by_spend', { models: countNoun(topModels.length, 'model', t) })
      : countNoun(topModels.length, 'model', t)
  return (
    <FloatingPopover
      align="end"
      trigger={
        <button
          type="button"
          title={t('usage.show_models', { models: countNoun(topModels.length, 'model', t) })}
          {...stylex.props(styles.modelsTrigger)}
        >
          <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
            {label}
          </span>
          <LauncherIcon name="chevronDown" size="xs" />
        </button>
      }
    >
      <div {...stylex.props(styles.modelsPopover)}>
        <div {...stylex.props(styles.modelsPopoverHead)}>{header}</div>
        {topModels.map(([name, costUsd]) => (
          <div key={name} {...stylex.props(styles.modelsPopoverRow)}>
            <span
              style={{
                flex: 1,
                minWidth: 0,
                overflow: 'hidden',
                textOverflow: 'ellipsis',
                whiteSpace: 'nowrap',
                color: 'var(--launcher-text-secondary)',
              }}
            >
              {name}
            </span>
            {totalCost > 0 ? (
              <div
                style={{
                  flexShrink: 0,
                  textAlign: 'right',
                  fontVariantNumeric: 'tabular-nums',
                }}
              >
                <div style={{ color: 'var(--launcher-text)' }}>{formatUsd(costUsd)}</div>
                <div style={{ color: 'var(--launcher-text-ghost)' }}>
                  {formatPercent(costUsd / totalCost)}
                </div>
              </div>
            ) : null}
          </div>
        ))}
      </div>
    </FloatingPopover>
  )
}

function MonthMiniStrip({
  dayMap,
  firstDay,
  dayPeak,
  byCost,
}: {
  dayMap: Map<string, DaySlice>
  firstDay: string
  dayPeak: number
  byCost: boolean
}) {
  const count = daysInMonth(firstDay)
  const prefix = firstDay.slice(0, 8)
  const width = 168
  const height = 20
  const gap = 1
  const barW = Math.max(1, (width - gap * (count - 1)) / Math.max(1, count))
  if (dayPeak <= 0) {
    return <div style={{ width, height, flexShrink: 0 }} />
  }
  return (
    <svg width={width} height={height} style={{ flexShrink: 0 }} aria-hidden="true">
      {Array.from({ length: count }, (_, idx) => {
        const iso = `${prefix}${String(idx + 1).padStart(2, '0')}`
        const slice = dayMap.get(iso)
        if (!slice) return null
        const x = idx * (barW + gap)
        let yTop = height
        return USAGE_PROVIDERS.map((p) => {
          const entry = providerDay(slice.byProvider, p)
          const val = byCost ? entry.costUsd : entry.totalTokens
          if (val <= 0) return null
          const h = Math.max(1.5, (val / dayPeak) * height)
          yTop = Math.max(0, yTop - h)
          return (
            <rect
              key={`${iso}-${p}`}
              x={x}
              y={yTop}
              width={barW}
              height={h}
              fill={usageProviderShade(p)}
            />
          )
        })
      })}
    </svg>
  )
}

function DailyUsageChart({
  history,
  metric,
  onMetricChange,
  eastAsian,
}: {
  history: UsageHistory
  metric: UsageMetric
  onMetricChange: (next: UsageMetric) => void
  eastAsian: boolean
}) {
  const { t } = useI18n()
  const plotRef = useRef<HTMLDivElement>(null)
  const [plotWidth, setPlotWidth] = useState(560)
  const rangeKey = `${history.sinceDay}:${history.untilDay}`
  const [hoverState, setHoverState] = useState<{ rangeKey: string; index: number } | null>(null)
  const hoverIdx = hoverState?.rangeKey === rangeKey ? hoverState.index : null
  const setHoverIdx = (next: number | null | ((prev: number | null) => number | null)) => {
    setHoverState((prev) => {
      const current = prev?.rangeKey === rangeKey ? prev.index : null
      const resolved = typeof next === 'function' ? next(current) : next
      return resolved === null ? null : { rangeKey, index: resolved }
    })
  }

  useEffect(() => {
    const el = plotRef.current
    if (!el || typeof ResizeObserver === 'undefined') return
    const update = () => {
      const w = el.clientWidth
      if (w > 40) setPlotWidth(w)
    }
    update()
    const ro = new ResizeObserver(update)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])

  const days = useMemo(
    () => enumerateDays(history.sinceDay, history.untilDay),
    [history.sinceDay, history.untilDay],
  )
  const dayMap = useMemo(() => {
    const m = new Map<string, DaySlice>()
    for (const d of history.daily) m.set(d.day, d)
    return m
  }, [history.daily])

  const series = useMemo(() => {
    return days.map((day) => {
      const slice = dayMap.get(day)
      return USAGE_PROVIDERS.map((p) => {
        if (!slice) return 0
        const entry = providerDay(slice.byProvider, p)
        return metric === 'cost' ? entry.costUsd : entry.totalTokens
      })
    })
  }, [days, dayMap, metric])

  const peak = useMemo(() => {
    let max = 0
    for (const row of series) {
      for (const v of row) {
        if (v > max) max = v
      }
    }
    return max
  }, [series])

  const { max: scaleMax, ticks } = useMemo(() => niceScale(peak, CHART_TICKS), [peak])
  const formatVal = (v: number) => (metric === 'cost' ? formatUsd(v) : formatTokensCompact(v))
  const toFraction = (v: number) =>
    scaleMax <= 0 ? 1 : 1 - (v / scaleMax) * (1 - CHART_PLOT_TOP / CHART_HEIGHT)

  // Paint heaviest series fill first so lighter series remain visible.
  const curves = useMemo(() => {
    const frac = (v: number) =>
      scaleMax <= 0 ? 1 : 1 - (v / scaleMax) * (1 - CHART_PLOT_TOP / CHART_HEIGHT)
    const totals = USAGE_PROVIDERS.map((p, pIdx) => ({
      provider: p,
      pIdx,
      sum: series.reduce((acc, row) => acc + (row[pIdx] ?? 0), 0),
    })).sort((a, b) => b.sum - a.sum)

    const step = series.length <= 1 ? 0 : plotWidth / (series.length - 1)
    return totals.map(({ provider, pIdx }) => {
      const pts: Array<readonly [number, number]> = series.map((row, idx) => [
        idx * step,
        frac(row[pIdx] ?? 0) * CHART_HEIGHT,
      ])
      const segments = smoothCurve(pts)
      let strokePath = ''
      let areaPath = ''
      if (segments.length > 0) {
        const first = segments[0]!
        strokePath = `M${first.from[0].toFixed(2)},${first.from[1].toFixed(2)}`
        for (const seg of segments) {
          strokePath += ` C${seg.c1[0].toFixed(2)},${seg.c1[1].toFixed(2)} ${seg.c2[0].toFixed(2)},${seg.c2[1].toFixed(2)} ${seg.to[0].toFixed(2)},${seg.to[1].toFixed(2)}`
        }
        areaPath = `${strokePath} L${plotWidth.toFixed(2)},${CHART_HEIGHT} L0,${CHART_HEIGHT} Z`
      } else if (pts.length === 1) {
        const [x, y] = pts[0]!
        strokePath = `M${x.toFixed(2)},${y.toFixed(2)} L${x.toFixed(2)},${y.toFixed(2)}`
      }
      return { provider, strokePath, areaPath }
    })
  }, [series, plotWidth, scaleMax])

  const activeIndex = hoverIdx !== null && hoverIdx < days.length ? hoverIdx : null
  const activeDay = activeIndex !== null ? days[activeIndex] ?? null : null
  const activeSlice = activeDay ? dayMap.get(activeDay) : undefined
  const activeFraction =
    activeIndex !== null && days.length > 1 ? activeIndex / (days.length - 1) : 0
  const hoverX =
    activeIndex !== null && days.length > 1
      ? (activeIndex / (days.length - 1)) * plotWidth
      : 0

  return (
    <div {...stylex.props(styles.chartCol)}>
      <div {...stylex.props(styles.chartHeader)}>
        <div {...stylex.props(styles.chartTitle)}>
          {metric === 'cost' ? t('usage.daily_cost') : t('usage.daily_processed_tokens')}
        </div>
        <Segmented
          compact
          aria-label={t('usage.breakdown')}
          value={metric}
          onValueChange={onMetricChange}
          options={[
            { value: 'cost', label: t('usage.cost_upper') },
            { value: 'tokens', label: t('usage.tokens_upper') },
          ]}
        />
        <div {...stylex.props(styles.legend)}>
          {USAGE_PROVIDERS.map((p) => (
            <span key={p} {...stylex.props(styles.legendItem)}>
              <span style={{ color: usageProviderShade(p), display: 'inline-flex' }}>
                <ProviderIcon provider={p} size="xs" />
              </span>
              <span>{usageProviderLabel(p)}</span>
            </span>
          ))}
        </div>
      </div>

      <div {...stylex.props(styles.plotRow)}>
        <div {...stylex.props(styles.yGutter)}>
          {ticks.map((tick) => (
            <span
              key={tick}
              {...stylex.props(styles.yTick)}
              style={{ top: Math.max(0, toFraction(tick) * CHART_HEIGHT - 7) }}
            >
              {tick === 0 ? '0' : formatVal(tick)}
            </span>
          ))}
        </div>

        <div
          ref={plotRef}
          tabIndex={0}
          role="img"
          aria-label={t('usage.chart_description', {
            metric: metric === 'cost' ? t('usage.cost') : t('usage.tokens'),
          })}
          {...stylex.props(styles.plotBox)}
          onMouseMove={(e) => {
            if (days.length === 0) return
            const rect = e.currentTarget.getBoundingClientRect()
            if (rect.width <= 0) return
            const fraction = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width))
            const idx = Math.min(
              days.length - 1,
              Math.round(fraction * Math.max(0, days.length - 1)),
            )
            setHoverIdx(idx)
          }}
          onMouseLeave={() => setHoverIdx(null)}
          onKeyDown={(e) => {
            if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return
            if (days.length === 0) return
            const last = days.length - 1
            if (e.key === 'ArrowLeft') {
              e.preventDefault()
              setHoverIdx((prev) => (prev === null ? last : Math.max(0, prev - 1)))
            } else if (e.key === 'ArrowRight') {
              e.preventDefault()
              setHoverIdx((prev) => (prev === null ? 0 : Math.min(last, prev + 1)))
            } else if (e.key === 'Home') {
              e.preventDefault()
              setHoverIdx(0)
            } else if (e.key === 'End') {
              e.preventDefault()
              setHoverIdx(last)
            } else if (e.key === 'Escape' && hoverIdx !== null) {
              e.preventDefault()
              setHoverIdx(null)
            }
          }}
        >
          <svg width={plotWidth} height={CHART_HEIGHT} style={{ display: 'block', overflow: 'visible' }}>
            {ticks.map((tick) => {
              const y = toFraction(tick) * CHART_HEIGHT
              return (
                <line
                  key={tick}
                  x1={0}
                  x2={plotWidth}
                  y1={y}
                  y2={y}
                  stroke="var(--launcher-border)"
                  strokeWidth={1}
                />
              )
            })}
            {curves.map(({ provider, areaPath }) =>
              areaPath ? (
                <path
                  key={`area-${provider}`}
                  d={areaPath}
                  fill={usageProviderShade(provider)}
                  fillOpacity={0.12}
                />
              ) : null,
            )}
            {curves.map(({ provider, strokePath }) =>
              strokePath ? (
                <path
                  key={`line-${provider}`}
                  d={strokePath}
                  fill="none"
                  stroke={usageProviderShade(provider)}
                  strokeWidth={2}
                  strokeLinecap="round"
                  strokeLinejoin="round"
                />
              ) : null,
            )}
            {activeIndex !== null ? (
              <line
                x1={hoverX}
                x2={hoverX}
                y1={CHART_PLOT_TOP}
                y2={CHART_HEIGHT}
                stroke="var(--launcher-text-ghost)"
                strokeWidth={1}
              />
            ) : null}
          </svg>

          {activeDay ? (
            <div
              {...stylex.props(styles.readout)}
              style={
                activeFraction <= 0.5
                  ? { left: `calc(${(activeFraction * 100).toFixed(2)}% + 12px)` }
                  : { right: `calc(${((1 - activeFraction) * 100).toFixed(2)}% + 12px)` }
              }
            >
              <div style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
                {formatDayShort(activeDay, eastAsian)}
              </div>
              {USAGE_PROVIDERS.map((p) => {
                const entry = activeSlice ? providerDay(activeSlice.byProvider, p) : { costUsd: 0, totalTokens: 0 }
                const v = metric === 'cost' ? entry.costUsd : entry.totalTokens
                return (
                  <div key={p} {...stylex.props(styles.readoutRow)}>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5, color: 'var(--launcher-text-secondary)' }}>
                      <span style={{ color: usageProviderShade(p), display: 'inline-flex' }}>
                        <ProviderIcon provider={p} size="xs" />
                      </span>
                      <span>{usageProviderLabel(p)}</span>
                    </span>
                    <span style={{ color: 'var(--launcher-text)' }}>{formatVal(v)}</span>
                  </div>
                )
              })}
              <div {...stylex.props(styles.readoutRow, styles.readoutTotal)}>
                <span>{t('usage.total')}</span>
                <span>
                  {formatVal(
                    activeSlice
                      ? metric === 'cost'
                        ? activeSlice.costUsd
                        : activeSlice.totalTokens
                      : 0,
                  )}
                </span>
              </div>
            </div>
          ) : null}
        </div>
      </div>

      <div {...stylex.props(styles.xAxis)}>
        <span>{days[0] ? formatDayShort(days[0], eastAsian) : ''}</span>
        <span>{days[Math.floor(days.length / 2)] ? formatDayShort(days[Math.floor(days.length / 2)]!, eastAsian) : ''}</span>
        <span>{days.at(-1) ? formatDayShort(days.at(-1)!, eastAsian) : ''}</span>
      </div>
    </div>
  )
}

function UsageSkeleton({ view }: { view: UsageViewMode }) {
  if (view === 'daily') {
    return (
      <div style={{ marginTop: 20, display: 'flex', flexDirection: 'column', gap: 20 }}>
        <div {...stylex.props(styles.dailyHero)}>
          <div {...stylex.props(styles.summaryCol)}>
            <Skeleton height={40} width={180} />
            <Skeleton height={44} />
            <Skeleton height={44} />
          </div>
          <div style={{ flex: 1, minWidth: 320 }}>
            <Skeleton height={260} />
          </div>
        </div>
        <Skeleton height={74} />
        <Skeleton height={180} />
      </div>
    )
  }
  return (
    <div {...stylex.props(styles.listCard)}>
      <div style={{ padding: 20, display: 'flex', flexDirection: 'column', gap: 16 }}>
        <Skeleton height={36} width={220} />
        <Skeleton height={72} />
        <Skeleton height={72} />
        <Skeleton height={72} />
      </div>
    </div>
  )
}

// Persist usage view preferences across page navigation (shared between full Usage
// and SingleProviderUsage, matching Desktop's Launcher state).
let persistedUsageView: UsageViewMode = 'daily'
let persistedUsageMetric: UsageMetric = 'cost'
let persistedUsageBreakdown: UsageBreakdown = 'model'
let persistedUsageWindow: UsageWindow = { trailingDays: 30 }
let persistedUsageProjectFilter = ''

export function UsageSettings({ projects }: { projects: Project[] }) {
  const { t, locale } = useI18n()
  const eastAsian = locale === 'zh-CN' || locale === 'ja'
  const [view, setViewState] = useState<UsageViewMode>(() => persistedUsageView)
  const [metric, setMetricState] = useState<UsageMetric>(() => persistedUsageMetric)
  const [breakdown, setBreakdownState] = useState<UsageBreakdown>(() => persistedUsageBreakdown)
  const [selectedWindow, setSelectedWindowState] = useState<UsageWindow>(() => persistedUsageWindow)
  const [projectFilter, setProjectFilterState] = useState(() => persistedUsageProjectFilter)

  const setView = (next: UsageViewMode) => {
    persistedUsageView = next
    setViewState(next)
  }
  const setMetric = (next: UsageMetric) => {
    persistedUsageMetric = next
    setMetricState(next)
  }
  const setBreakdown = (next: UsageBreakdown) => {
    persistedUsageBreakdown = next
    setBreakdownState(next)
  }
  const setSelectedWindow = (next: UsageWindow) => {
    persistedUsageWindow = next
    setSelectedWindowState(next)
  }
  const setProjectFilter = (next: string) => {
    persistedUsageProjectFilter = next
    setProjectFilterState(next)
  }

  const effectiveWindow = view === 'monthly' ? MONTHLY_WINDOW : selectedWindow
  const usageQuery = useUsageHistory(effectiveWindow, projects)
  const rawHistory = usageQuery.data

  // Prevent mismatched window shapes (trailing days vs 12-month statement)
  // from masquerading as each other while a view switch scan is in flight.
  const history =
    rawHistory && isMonthlyWindow(rawHistory.window) === (view === 'monthly')
      ? rawHistory
      : undefined

  const [rangeStart, rangeEnd] = history
    ? [history.sinceDay, history.untilDay]
    : usageWindowBounds(effectiveWindow)

  const rangeCaption =
    view === 'monthly'
      ? t('usage.range', {
          start: formatMonthShort(rangeStart, eastAsian),
          end: formatMonthShort(rangeEnd, eastAsian),
        })
      : t('usage.range', {
          start: formatDayShort(rangeStart, eastAsian),
          end: formatDayShort(rangeEnd, eastAsian),
        })

  const dayMap = useMemo(() => {
    const m = new Map<string, DaySlice>()
    for (const d of history?.daily ?? []) m.set(d.day, d)
    return m
  }, [history?.daily])

  const monthMap = useMemo(() => {
    const m = new Map<string, MonthSlice>()
    for (const item of history?.months ?? []) m.set(item.firstDay, item)
    return m
  }, [history?.months])

  const sortedProviders = useMemo(() => {
    const list = [...(history?.providers ?? [])]
    if (metric === 'tokens') {
      list.sort((a, b) => b.totalTokens - a.totalTokens)
    }
    return list
  }, [history?.providers, metric])

  const byCost = (history?.costUsd ?? 0) > 0

  const filteredProjects = useMemo(() => {
    const raw = history?.projects ?? []
    const q = projectFilter.trim().toLowerCase()
    if (!q) return raw
    return raw.filter((item) => {
      const { name } = resolveProjectIdentity(item, projects, t, history?.homeDir)
      return name.toLowerCase().includes(q) || item.path.toLowerCase().includes(q)
    })
  }, [history?.projects, history?.homeDir, projectFilter, projects, t])

  const projectPeak = useMemo(() => {
    let max = 0
    for (const p of filteredProjects) {
      const v = byCost ? p.costUsd : p.totalTokens
      if (v > max) max = v
    }
    return max
  }, [filteredProjects, byCost])

  const monthlyTimeline = useMemo(() => {
    if (!history || history.months.length === 0) return []
    const earliest = history.months[0]!.firstDay
    return enumerateMonths(earliest, history.untilDay).reverse()
  }, [history])

  const monthPeak = useMemo(() => {
    let max = 0
    for (const m of history?.months ?? []) {
      const v = byCost ? m.costUsd : m.totalTokens
      if (v > max) max = v
    }
    return max
  }, [history?.months, byCost])

  const monthDayPeak = useMemo(() => {
    let max = 0
    for (const d of history?.daily ?? []) {
      const v = byCost ? d.costUsd : d.totalTokens
      if (v > max) max = v
    }
    return max
  }, [history?.daily, byCost])

  const fillLayout = view === 'monthly' || view === 'projects'

  const renderMetricStrip = (h: UsageHistory) => {
    const activeDays = h.daily.filter((d) => d.totalTokens > 0).length
    const dailyAvg = activeDays === 0 ? 0 : h.totalTokens / activeDays
    const observedInput = h.totals.uncachedInput + h.totals.cachedInput
    const cachedShare = observedInput === 0 ? 0 : h.totals.cachedInput / observedInput
    const savingsDetail =
      h.costUsd > 0
        ? t('usage.raw_cost_multiple', {
            multiple: (h.quality.cacheSavingsUsd / h.costUsd).toFixed(1),
          })
        : t('usage.vs_full_input_rates')

    const tiles: Array<[string, string, string]> = [
      [
        t('usage.processed_tokens'),
        formatTokensCompact(h.totalTokens),
        t('usage.per_active_day', { count: formatTokensCompact(dailyAvg) }),
      ],
      [
        t('usage.cached_input'),
        formatTokensCompact(h.totals.cachedInput),
        t('usage.observed_input_share', { share: formatPercent(cachedShare) }),
      ],
      [
        t('usage.uncached_input'),
        formatTokensCompact(h.totals.uncachedInput),
        t('usage.cache_writes', { count: formatTokensCompact(h.totals.cacheCreation) }),
      ],
      [
        t('usage.output'),
        formatTokensCompact(h.totals.output),
        t('usage.includes_reasoning', { count: formatTokensCompact(h.totals.reasoning) }),
      ],
      [t('usage.cache_savings'), formatUsd(h.quality.cacheSavingsUsd), savingsDetail],
    ]

    return (
      <div {...stylex.props(styles.metricStrip)}>
        {tiles.map(([label, val, detail], idx) => (
          <div
            key={label}
            {...stylex.props(styles.metricCell, idx > 0 && styles.metricCellBorder)}
          >
            <span {...stylex.props(styles.metricSub)}>{label}</span>
            <span {...stylex.props(styles.metricValue)}>{val}</span>
            <span {...stylex.props(styles.metricSub)}>{detail}</span>
          </div>
        ))}
      </div>
    )
  }

  return (
    <div {...stylex.props(styles.page, fillLayout && styles.pageFill)}>
      <div {...stylex.props(styles.inner, fillLayout && styles.innerFill)}>
        <div {...stylex.props(styles.topBar)}>
          <div {...stylex.props(styles.rangeLabel)}>{rangeCaption}</div>
          <div {...stylex.props(styles.controls)}>
            <Segmented
              aria-label={t('settings.usage')}
              value={view}
              onValueChange={setView}
              options={[
                { value: 'daily', label: t('usage.daily') },
                { value: 'monthly', label: t('usage.monthly') },
                { value: 'projects', label: t('usage.projects') },
              ]}
            />
            {view !== 'monthly' ? (
              <ActionMenu
                align="end"
                sections={[
                  {
                    items: WINDOW_CHOICES.map((win) => ({
                      id: windowChoiceKey(win),
                      label: windowChoiceLabel(win, t),
                      selected: windowChoiceKey(win) === windowChoiceKey(selectedWindow),
                      onSelect: () => setSelectedWindow(win),
                    })),
                  },
                ]}
                trigger={
                  <MenuChip outlined xstyle={styles.windowChip}>
                    <span>{windowChoiceLabel(selectedWindow, t)}</span>
                    <LauncherIcon name="chevronDown" size="xs" />
                  </MenuChip>
                }
              />
            ) : null}
            <HintTooltip label={usageQuery.isFetching ? t('usage.scanning') : t('usage.rescan')}>
              <IconButton
                icon={usageQuery.isFetching ? 'loaderCircle' : 'rotateCw'}
                size="md"
                outlined
                disabled={usageQuery.isFetching}
                spin={usageQuery.isFetching}
                aria-label={t('usage.rescan')}
                onClick={() => {
                  if (usageQuery.isFetching) return
                  void usageQuery.refetch().then((res) => {
                    if (res.isError && history) {
                      toast.error(
                        t('usage.refresh_failed', {
                          error:
                            res.error instanceof Error ? res.error.message : String(res.error),
                        }),
                      )
                    }
                  })
                }}
              />
            </HintTooltip>
          </div>
        </div>

        {usageQuery.isError && !history ? (
          <div {...stylex.props(styles.errorCard)}>
            <span>
              {t('usage.refresh_failed', {
                error:
                  usageQuery.error instanceof Error
                    ? usageQuery.error.message
                    : String(usageQuery.error),
              })}
            </span>
            <Button variant="secondary" size="sm" onClick={() => void usageQuery.refetch()}>
              {t('provider_page.retry')}
            </Button>
          </div>
        ) : !history ? (
          <UsageSkeleton view={view} />
        ) : (
          <>
            {history.errors.length > 0 || history.pricing === 'unavailable' ? (
              <div {...stylex.props(styles.noticeBox)}>
                {history.errors.map((err, i) => (
                  <div key={i}>{err}</div>
                ))}
                {history.pricing === 'unavailable' ? (
                  <div>{t('usage.rates_unavailable')}</div>
                ) : null}
              </div>
            ) : null}

            {view === 'daily' ? (
              <>
                <div {...stylex.props(styles.dailyHero)}>
                  <div {...stylex.props(styles.summaryCol)}>
                    <div {...stylex.props(styles.headlineBlock)}>
                      <div {...stylex.props(styles.kicker)}>
                        {metric === 'cost'
                          ? t('usage.raw_token_cost')
                          : t('usage.processed_tokens_upper')}
                      </div>
                      <div {...stylex.props(styles.heroNumber)}>
                        {metric === 'cost'
                          ? `${formatUsd(history.costUsd)}*`
                          : formatTokensCompact(history.totalTokens)}
                      </div>
                      <div {...stylex.props(styles.caption)}>
                        {metric === 'cost'
                          ? t('usage.full_api_rate_note')
                          : t('usage.sessions_summary', { count: formatCount(history.sessions) })}
                      </div>
                    </div>

                    {sortedProviders.length === 0 ? (
                      <div {...stylex.props(styles.caption)}>{t('usage.no_activity_window')}</div>
                    ) : (
                      sortedProviders.map((slice) => {
                        const share = metric === 'cost' ? slice.costShare : slice.tokenShare
                        const shade = usageProviderShade(slice.provider)
                        const detail =
                          metric === 'cost'
                            ? t('usage.cost_share', {
                                share: formatPercent(share),
                                tokens: formatTokensCompact(slice.totalTokens),
                              })
                            : t('usage.token_share', {
                                share: formatPercent(share),
                                cost: formatUsd(slice.costUsd),
                              })
                        return (
                          <div key={slice.provider} {...stylex.props(styles.providerBar)}>
                            <div {...stylex.props(styles.providerBarHead)}>
                              <span style={{ color: shade, display: 'inline-flex' }}>
                                <ProviderIcon provider={slice.provider} size="sm" />
                              </span>
                              <span {...stylex.props(styles.providerBarName)}>
                                {usageProviderLabel(slice.provider)}
                              </span>
                              <span {...stylex.props(styles.tabular)}>
                                {metric === 'cost'
                                  ? formatUsd(slice.costUsd)
                                  : formatTokensCompact(slice.totalTokens)}
                              </span>
                            </div>
                            <div {...stylex.props(styles.barTrack)}>
                              <div
                                {...stylex.props(styles.barFill)}
                                style={{
                                  width: `${Math.max(0, Math.min(100, share * 100))}%`,
                                  backgroundColor: shade,
                                }}
                              />
                            </div>
                            <div {...stylex.props(styles.caption)}>{detail}</div>
                          </div>
                        )
                      })
                    )}
                  </div>

                  <DailyUsageChart
                    history={history}
                    metric={metric}
                    onMetricChange={setMetric}
                    eastAsian={eastAsian}
                  />
                </div>

                {renderMetricStrip(history)}

                <div {...stylex.props(styles.bottomRow)}>
                  <div {...stylex.props(styles.breakdownCol)}>
                    <div {...stylex.props(styles.breakdownHead)}>
                      <span {...stylex.props(styles.sectionLabel)}>{t('usage.breakdown')}</span>
                      <Segmented
                        compact
                        aria-label={t('usage.breakdown')}
                        value={breakdown}
                        onValueChange={setBreakdown}
                        options={[
                          { value: 'model', label: t('usage.model_upper') },
                          { value: 'day', label: t('usage.day_upper') },
                        ]}
                      />
                    </div>

                    {breakdown === 'model' ? (
                      <div>
                        <div {...stylex.props(styles.tableHeadRow)}>
                          <span style={{ flex: 1, minWidth: 0 }}>{t('usage.model')}</span>
                          <span {...stylex.props(styles.numCell)} style={{ width: 84 }}>
                            {t('usage.cost')}
                          </span>
                          <span {...stylex.props(styles.numCell)} style={{ width: 64 }}>
                            {t('usage.share')}
                          </span>
                          <span {...stylex.props(styles.numCell)} style={{ width: 84 }}>
                            {t('usage.tokens')}
                          </span>
                        </div>
                        {history.models.length === 0 ? (
                          <div {...stylex.props(styles.emptyRow)}>
                            {t('usage.no_activity_window')}
                          </div>
                        ) : (
                          history.models.map((m) => (
                            <div
                              key={`${m.provider}:${m.model}`}
                              {...stylex.props(styles.tableDataRow)}
                            >
                              <div
                                style={{
                                  flex: 1,
                                  minWidth: 0,
                                  display: 'flex',
                                  alignItems: 'center',
                                  gap: 7,
                                }}
                              >
                                <span
                                  style={{
                                    color: usageProviderShade(m.provider),
                                    display: 'inline-flex',
                                    flexShrink: 0,
                                  }}
                                >
                                  <ProviderIcon provider={m.provider} size="xs" />
                                </span>
                                <span
                                  style={{
                                    overflow: 'hidden',
                                    textOverflow: 'ellipsis',
                                    whiteSpace: 'nowrap',
                                    color: 'var(--launcher-text)',
                                  }}
                                >
                                  {m.model}
                                </span>
                              </div>
                              <span
                                {...stylex.props(styles.numCell)}
                                style={{ width: 84, color: 'var(--launcher-text)' }}
                              >
                                {formatUsd(m.costUsd)}
                              </span>
                              <span
                                {...stylex.props(styles.numCell)}
                                style={{ width: 64, color: 'var(--launcher-text-tertiary)' }}
                              >
                                {formatPercent(m.costShare)}
                              </span>
                              <span
                                {...stylex.props(styles.numCell)}
                                style={{ width: 84, color: 'var(--launcher-text-tertiary)' }}
                              >
                                {formatTokensCompact(m.totalTokens)}
                              </span>
                            </div>
                          ))
                        )}
                      </div>
                    ) : (
                      <div>
                        <div {...stylex.props(styles.tableHeadRow)}>
                          <span style={{ flex: 1, minWidth: 0 }}>{t('usage.day')}</span>
                          {USAGE_PROVIDERS.map((p) => (
                            <span key={p} {...stylex.props(styles.numCell)} style={{ width: 84 }}>
                              {usageProviderLabel(p)}
                            </span>
                          ))}
                          <span {...stylex.props(styles.numCell)} style={{ width: 84 }}>
                            {t('usage.total')}
                          </span>
                          <span {...stylex.props(styles.numCell)} style={{ width: 84 }}>
                            {t('usage.tokens')}
                          </span>
                        </div>
                        {history.daily.length === 0 ? (
                          <div {...stylex.props(styles.emptyRow)}>
                            {t('usage.no_activity_window')}
                          </div>
                        ) : (
                          history.daily
                            .slice()
                            .reverse()
                            .slice(0, 8)
                            .map((d) => (
                              <div key={d.day} {...stylex.props(styles.tableDataRow)}>
                                <span
                                  style={{
                                    flex: 1,
                                    minWidth: 0,
                                    color: 'var(--launcher-text)',
                                  }}
                                >
                                  {formatDayShort(d.day, eastAsian)}
                                </span>
                                {USAGE_PROVIDERS.map((p) => (
                                  <span
                                    key={p}
                                    {...stylex.props(styles.numCell)}
                                    style={{ width: 84, color: 'var(--launcher-text-tertiary)' }}
                                  >
                                    {formatUsd(providerDay(d.byProvider, p).costUsd)}
                                  </span>
                                ))}
                                <span
                                  {...stylex.props(styles.numCell)}
                                  style={{ width: 84, color: 'var(--launcher-text)' }}
                                >
                                  {formatUsd(d.costUsd)}
                                </span>
                                <span
                                  {...stylex.props(styles.numCell)}
                                  style={{ width: 84, color: 'var(--launcher-text-tertiary)' }}
                                >
                                  {formatTokensCompact(d.totalTokens)}
                                </span>
                              </div>
                            ))
                        )}
                      </div>
                    )}
                  </div>

                  <div {...stylex.props(styles.qualityCol)}>
                    <span {...stylex.props(styles.sectionLabel)}>{t('usage.cost_quality')}</span>
                    <div>
                      <div {...stylex.props(styles.qualityRow)}>
                        <span style={{ color: 'var(--launcher-text-secondary)' }}>
                          {t('usage.provider_reported')}
                        </span>
                        <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text)' }}>
                          {formatPercent(history.quality.providerReportedShare)}
                        </span>
                      </div>
                      <div {...stylex.props(styles.qualityRow)}>
                        <span style={{ color: 'var(--launcher-text-secondary)' }}>
                          {t('usage.model_priced')}
                        </span>
                        <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text)' }}>
                          {formatPercent(history.quality.modelPricedShare)}
                        </span>
                      </div>
                      <div {...stylex.props(styles.qualityRow)}>
                        <span style={{ color: 'var(--launcher-text-secondary)' }}>
                          {t('usage.unpriced')}
                        </span>
                        <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text)' }}>
                          {formatPercent(history.quality.unpricedShare)}
                        </span>
                      </div>
                      <div {...stylex.props(styles.qualityRow)}>
                        <span style={{ color: 'var(--launcher-text-secondary)' }}>
                          {t('usage.cache_savings')}
                        </span>
                        <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text)' }}>
                          {formatUsd(history.quality.cacheSavingsUsd)}
                        </span>
                      </div>
                    </div>
                  </div>
                </div>
              </>
            ) : view === 'monthly' ? (
              <div {...stylex.props(styles.listCard)}>
                <div {...stylex.props(styles.listCardHead)}>
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div {...stylex.props(styles.listCardTitle)}>{t('usage.last_12_months')}</div>
                    <div {...stylex.props(styles.caption)} style={{ marginTop: 3 }}>
                      {t('usage.tokens_and_sessions', {
                        tokens: formatTokensCompact(history.totalTokens),
                        sessions: countNoun(history.sessions, 'session', t),
                      })}
                    </div>
                  </div>
                  <div {...stylex.props(styles.listCardTotal)}>
                    {byCost ? formatUsd(history.costUsd) : formatTokensCompact(history.totalTokens)}
                  </div>
                </div>

                <div {...stylex.props(styles.listBody)}>
                  {monthlyTimeline.length === 0 ? (
                    <div {...stylex.props(styles.emptyRow)}>{t('usage.no_activity_12_months')}</div>
                  ) : (
                    monthlyTimeline.map((firstDay, idx) => {
                      const last = idx + 1 === monthlyTimeline.length
                      const slice = monthMap.get(firstDay)
                      if (!slice) {
                        return (
                          <div
                            key={firstDay}
                            {...stylex.props(styles.emptyMonthRow, last && styles.statementRowLast)}
                          >
                            <span style={{ color: 'var(--launcher-text-tertiary)' }}>
                              {formatMonth(firstDay, eastAsian)}
                            </span>
                            <span style={{ color: 'var(--launcher-text-ghost)' }}>
                              {t('usage.no_activity')}
                            </span>
                          </div>
                        )
                      }
                      const currentMonth = firstOfMonth(history.untilDay) === firstDay
                      const val = byCost ? slice.costUsd : slice.totalTokens
                      return (
                        <div
                          key={firstDay}
                          {...stylex.props(styles.statementRow, last && styles.statementRowLast)}
                        >
                          <div style={{ display: 'flex', alignItems: 'baseline', gap: 8 }}>
                            <span style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
                              {formatMonth(firstDay, eastAsian)}
                            </span>
                            {currentMonth ? (
                              <span
                                style={{
                                  fontSize: 'var(--launcher-font-subhead, 12px)',
                                  color: 'var(--launcher-text-ghost)',
                                }}
                              >
                                {t('usage.so_far')}
                              </span>
                            ) : null}
                            <span style={{ flex: 1 }} />
                            <span
                              {...stylex.props(styles.tabular)}
                              style={{
                                fontSize: 'var(--launcher-font-headline, 14px)',
                                fontWeight: 500,
                                color: 'var(--launcher-text)',
                              }}
                            >
                              {byCost
                                ? formatUsd(slice.costUsd)
                                : formatTokensCompact(slice.totalTokens)}
                            </span>
                          </div>

                          <div
                            style={{
                              marginTop: 2,
                              display: 'flex',
                              alignItems: 'flex-end',
                              justifyContent: 'space-between',
                              gap: 12,
                            }}
                          >
                            <span {...stylex.props(styles.caption)} style={{ minWidth: 0 }}>
                              {t('usage.month_caption', {
                                tokens: formatTokensCompact(slice.totalTokens),
                                sessions: countNoun(slice.sessions, 'session', t),
                                days: countNoun(slice.activeDays, 'active day', t),
                              })}
                            </span>
                            <MonthMiniStrip
                              dayMap={dayMap}
                              firstDay={firstDay}
                              dayPeak={monthDayPeak}
                              byCost={byCost}
                            />
                          </div>

                          <div style={{ marginTop: 9 }}>
                            <SplitProviderBar
                              length={monthPeak > 0 ? val / monthPeak : 0}
                              byProvider={slice.byProvider}
                              byCost={byCost}
                            />
                          </div>

                          <div
                            style={{
                              marginTop: 7,
                              display: 'flex',
                              alignItems: 'center',
                              justifyContent: 'space-between',
                              gap: 12,
                            }}
                          >
                            <ProviderValueRow byProvider={slice.byProvider} byCost={byCost} />
                            <TopModelsDropdown
                              topModels={slice.topModels}
                              totalCost={slice.costUsd}
                            />
                          </div>
                        </div>
                      )
                    })
                  )}
                </div>
              </div>
            ) : (
              <div {...stylex.props(styles.listCard)}>
                <div {...stylex.props(styles.listCardHead)}>
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div {...stylex.props(styles.listCardTitle)}>{t('usage.by_project')}</div>
                    <div
                      style={{
                        marginTop: 3,
                        display: 'flex',
                        alignItems: 'baseline',
                        gap: 6,
                        fontSize: 'var(--launcher-font-subhead, 12px)',
                      }}
                    >
                      <span
                        {...stylex.props(styles.tabular)}
                        style={{ fontWeight: 500, color: 'var(--launcher-text)', flexShrink: 0 }}
                      >
                        {byCost
                          ? formatUsd(history.costUsd)
                          : formatTokensCompact(history.totalTokens)}
                      </span>
                      <span
                        style={{
                          color: 'var(--launcher-text-tertiary)',
                          overflow: 'hidden',
                          textOverflow: 'ellipsis',
                          whiteSpace: 'nowrap',
                        }}
                      >
                        ·{' '}
                        {projectFilter.trim()
                          ? t('usage.projects_shown', {
                              shown: filteredProjects.length,
                              projects: countNoun(history.projects.length, 'project', t),
                            })
                          : t('usage.projects_caption', {
                              projects: countNoun(history.projects.length, 'project', t),
                              tokens: formatTokensCompact(history.totalTokens),
                              sessions: countNoun(history.sessions, 'session', t),
                            })}
                      </span>
                    </div>
                  </div>
                  <div style={{ width: 240, flexShrink: 0 }}>
                    <TextField
                      leadingIcon="search"
                      value={projectFilter}
                      onChange={(e) => setProjectFilter(e.target.value)}
                      placeholder={t('usage.filter_projects')}
                    />
                  </div>
                </div>

                {history.projects.length === 0 ? (
                  <div {...stylex.props(styles.emptyRow)}>{t('usage.no_activity_window')}</div>
                ) : filteredProjects.length === 0 ? (
                  <div {...stylex.props(styles.emptyRow)}>{t('usage.no_projects_match')}</div>
                ) : (
                  <div style={{ flex: 1, minHeight: 0, paddingInline: 20 }}>
                    <Virtuoso
                      style={{ height: '100%' }}
                      data={filteredProjects}
                      itemContent={(idx, item) => {
                        const { name, pathCaption } = resolveProjectIdentity(
                          item,
                          projects,
                          t,
                          history.homeDir,
                        )
                        const val = byCost ? item.costUsd : item.totalTokens
                        const parts: string[] = []
                        if (byCost && item.costShare > 0) {
                          parts.push(
                            t('usage.percent_of_cost', { share: formatPercent(item.costShare) }),
                          )
                        }
                        parts.push(
                          t('usage.token_count', { count: formatTokensCompact(item.totalTokens) }),
                        )
                        parts.push(countNoun(item.sessions, 'session', t))
                        if (item.lastDay) {
                          parts.push(
                            t('usage.last_active', {
                              date: formatDayShort(item.lastDay, eastAsian),
                            }),
                          )
                        }
                        const last = idx + 1 === filteredProjects.length
                        return (
                          <div
                            {...stylex.props(styles.statementRow, last && styles.statementRowLast)}
                          >
                            <div style={{ display: 'flex', alignItems: 'baseline', gap: 8 }}>
                              <span style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
                                {name}
                              </span>
                              {pathCaption ? (
                                <span
                                  style={{
                                    minWidth: 0,
                                    overflow: 'hidden',
                                    textOverflow: 'ellipsis',
                                    whiteSpace: 'nowrap',
                                    fontSize: 'var(--launcher-font-subhead, 12px)',
                                    color: 'var(--launcher-text-ghost)',
                                  }}
                                >
                                  {pathCaption}
                                </span>
                              ) : null}
                              <span style={{ flex: 1 }} />
                              <span
                                {...stylex.props(styles.tabular)}
                                style={{
                                  fontSize: 'var(--launcher-font-headline, 14px)',
                                  fontWeight: 500,
                                  color: 'var(--launcher-text)',
                                  flexShrink: 0,
                                }}
                              >
                                {byCost
                                  ? formatUsd(item.costUsd)
                                  : formatTokensCompact(item.totalTokens)}
                              </span>
                            </div>

                            <div {...stylex.props(styles.caption)} style={{ marginTop: 2 }}>
                              {parts.join(' · ')}
                            </div>

                            <div style={{ marginTop: 9 }}>
                              <SplitProviderBar
                                length={projectPeak > 0 ? val / projectPeak : 0}
                                byProvider={item.byProvider}
                                byCost={byCost}
                              />
                            </div>

                            <div
                              style={{
                                marginTop: 7,
                                display: 'flex',
                                alignItems: 'center',
                                justifyContent: 'space-between',
                                gap: 12,
                              }}
                            >
                              <ProviderValueRow byProvider={item.byProvider} byCost={byCost} />
                              <TopModelsDropdown
                                topModels={item.topModels}
                                totalCost={item.costUsd}
                              />
                            </div>
                          </div>
                        )
                      }}
                    />
                  </div>
                )}
              </div>
            )}

            <div {...stylex.props(styles.auditFooter)}>
              {t('usage.scan_summary', {
                scanned: formatCount(history.scannedFiles),
                skipped: formatCount(history.skippedFiles),
                records: formatCount(history.records),
                seconds: (
                  history.scanDuration.secs +
                  history.scanDuration.nanos / 1_000_000_000
                ).toFixed(1),
              })}
            </div>
          </>
        )}
      </div>
    </div>
  )
}

/**
 * Single-provider Usage view used inside `ProviderSettingsPage` (matching
 * `src/app/provider_page.rs::render_provider_usage_detail`).
 */
export function SingleProviderUsage({
  provider,
  projects,
  onOpenFullUsage,
}: {
  provider: ProviderKind
  projects: Project[]
  onOpenFullUsage?: () => void
}) {
  const { t, locale } = useI18n()
  const eastAsian = locale === 'zh-CN' || locale === 'ja'
  const usageProvider = usageProviderForKind(provider)
  const [metric, setMetricState] = useState<UsageMetric>(() => persistedUsageMetric)
  const [selectedWindow, setSelectedWindowState] = useState<UsageWindow>(
    () => persistedUsageWindow,
  )
  const setMetric = (next: UsageMetric) => {
    persistedUsageMetric = next
    setMetricState(next)
  }
  const setSelectedWindow = (next: UsageWindow) => {
    persistedUsageWindow = next
    setSelectedWindowState(next)
  }

  const usageQuery = useUsageHistory(selectedWindow, projects)
  const history =
    usageQuery.data && !isMonthlyWindow(usageQuery.data.window) ? usageQuery.data : undefined

  if (!usageProvider) {
    return (
      <div {...stylex.props(styles.sectionCard)}>
        <div style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
          {t('provider_page.usage_unsupported')}
        </div>
        <div {...stylex.props(styles.caption)}>{t('provider_page.usage_unsupported_hint')}</div>
      </div>
    )
  }

  const shade = usageProviderShade(usageProvider)
  const slice = history?.providers.find((p) => p.provider === usageProvider)
  const totalCost = slice?.costUsd ?? 0
  const totalTokens = slice?.totalTokens ?? 0
  const costShare = slice?.costShare ?? 0
  const tokenShare = slice?.tokenShare ?? 0

  const days = history ? enumerateDays(history.sinceDay, history.untilDay) : []
  const dayMap = new Map<string, DaySlice>()
  for (const d of history?.daily ?? []) dayMap.set(d.day, d)
  const dailyValues = days.map((day) => {
    const entry = dayMap.get(day)
    const pDay = entry ? providerDay(entry.byProvider, usageProvider) : { costUsd: 0, totalTokens: 0 }
    return {
      day,
      value: metric === 'cost' ? pDay.costUsd : pDay.totalTokens,
    }
  })
  const activeDays = dailyValues.filter((d) => d.value > 0).length
  const peakDay = dailyValues.reduce((acc, d) => Math.max(acc, d.value), 0)

  const providerModels = (history?.models ?? [])
    .filter((m) => m.provider === usageProvider)
    .slice()
    .sort((a, b) =>
      metric === 'cost' ? b.costUsd - a.costUsd : b.totalTokens - a.totalTokens,
    )
  const maxModelVal = providerModels.reduce(
    (acc, m) => Math.max(acc, metric === 'cost' ? m.costUsd : m.totalTokens),
    0,
  )

  const providerProjects = (history?.projects ?? [])
    .map((p) => {
      const pDay = providerDay(p.byProvider, usageProvider)
      return { project: p, costUsd: pDay.costUsd, totalTokens: pDay.totalTokens }
    })
    .filter((item) => item.totalTokens > 0 || item.costUsd > 0)
    .sort((a, b) =>
      metric === 'cost' ? b.costUsd - a.costUsd : b.totalTokens - a.totalTokens,
    )
    .slice(0, 10)
  const maxProjVal = providerProjects.reduce(
    (acc, p) => Math.max(acc, metric === 'cost' ? p.costUsd : p.totalTokens),
    0,
  )

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
        <div style={{ display: 'inline-flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
          <Segmented
            compact
            aria-label={t('settings.usage')}
            value={metric}
            onValueChange={setMetric}
            options={[
              { value: 'cost', label: t('usage.cost_upper') },
              { value: 'tokens', label: t('usage.tokens_upper') },
            ]}
          />
          <ActionMenu
            align="end"
            sections={[
              {
                items: WINDOW_CHOICES.map((win) => ({
                  id: windowChoiceKey(win),
                  label: windowChoiceLabel(win, t),
                  selected: windowChoiceKey(win) === windowChoiceKey(selectedWindow),
                  onSelect: () => setSelectedWindow(win),
                })),
              },
            ]}
            trigger={
              <MenuChip outlined xstyle={styles.windowChip}>
                <span>{windowChoiceLabel(selectedWindow, t)}</span>
                <LauncherIcon name="chevronDown" size="xs" />
              </MenuChip>
            }
          />
          <Button
            variant="secondary"
            size="md"
            disabled={usageQuery.isFetching}
            onClick={() => void usageQuery.refetch()}
          >
            <LauncherIcon
              name={usageQuery.isFetching ? 'loaderCircle' : 'rotateCw'}
              size="sm"
              spin={usageQuery.isFetching}
            />
            <span>{t('common.refresh')}</span>
          </Button>
        </div>
        {onOpenFullUsage ? (
          <Button variant="ghost" size="md" onClick={onOpenFullUsage}>
            <span>{t('provider_page.open_full_usage')}</span>
            <LauncherIcon name="arrowUpRight" size="xs" />
          </Button>
        ) : null}
      </div>

      {usageQuery.isPending && !history ? (
        <div {...stylex.props(styles.sectionCard)}>
          <Skeleton height={28} width={160} />
          <Skeleton height={120} />
        </div>
      ) : !history ? (
        <div {...stylex.props(styles.sectionCard)}>
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 12 }}>
            <span style={{ color: 'var(--launcher-text-secondary)' }}>
              {t('provider_page.usage_load_failed')}
            </span>
            <Button variant="secondary" size="sm" onClick={() => void usageQuery.refetch()}>
              {t('provider_page.retry')}
            </Button>
          </div>
        </div>
      ) : (
        <>
          <div {...stylex.props(styles.kpiGrid)}>
            <div {...stylex.props(styles.sectionCard)}>
              <span {...stylex.props(styles.caption)}>{t('usage.raw_token_cost')}</span>
              <span {...stylex.props(styles.kpiValue)}>{formatUsd(totalCost)}*</span>
              <span {...stylex.props(styles.caption)}>
                {t('usage.percent_of_cost', { share: formatPercent(costShare) })}
              </span>
            </div>
            <div {...stylex.props(styles.sectionCard)}>
              <span {...stylex.props(styles.caption)}>{t('usage.processed_tokens')}</span>
              <span {...stylex.props(styles.kpiValue)}>{formatTokensCompact(totalTokens)}</span>
              <span {...stylex.props(styles.caption)}>
                {t('usage.token_share', {
                  share: formatPercent(tokenShare),
                  cost: formatUsd(totalCost),
                })}
              </span>
            </div>
            <div {...stylex.props(styles.sectionCard)}>
              <span {...stylex.props(styles.caption)}>{t('provider_page.active_days_label')}</span>
              <span {...stylex.props(styles.kpiValue)}>
                {activeDays} / {days.length}
              </span>
              <span {...stylex.props(styles.caption)}>
                {t('usage.range', {
                  start: formatDayShort(history.sinceDay, eastAsian),
                  end: formatDayShort(history.untilDay, eastAsian),
                })}
              </span>
            </div>
          </div>

          <div {...stylex.props(styles.sectionCard)}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between' }}>
              <span style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
                {metric === 'cost' ? t('usage.daily_cost') : t('usage.daily_processed_tokens')}
              </span>
              <span {...stylex.props(styles.caption)}>
                {formatDayShort(history.sinceDay, eastAsian)} –{' '}
                {formatDayShort(history.untilDay, eastAsian)}
              </span>
            </div>
            <div {...stylex.props(styles.singleBarsWrap)}>
              {dailyValues.map(({ day, value }) => {
                const ratio = peakDay > 0 ? Math.max(0, Math.min(1, value / peakDay)) : 0
                const h = value > 0 ? Math.max(4, ratio * 110) : 2
                const formatted =
                  metric === 'cost' ? formatUsd(value) : formatTokensCompact(value)
                return (
                  <HintTooltip
                    key={day}
                    label={`${formatDayShort(day, eastAsian)}: ${formatted}`}
                  >
                    <div
                      tabIndex={0}
                      {...stylex.props(styles.singleBar)}
                      style={{
                        height: h,
                        backgroundColor: value > 0 ? shade : 'var(--launcher-overlay)',
                      }}
                    />
                  </HintTooltip>
                )
              })}
            </div>
          </div>

          <div {...stylex.props(styles.sectionCard)}>
            <span style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
              {t('usage.model')}
            </span>
            {providerModels.length === 0 ? (
              <div {...stylex.props(styles.caption)}>{t('usage.no_activity_window')}</div>
            ) : (
              providerModels.map((m) => {
                const v = metric === 'cost' ? m.costUsd : m.totalTokens
                const pct = maxModelVal > 0 ? Math.max(2, (v / maxModelVal) * 100) : 0
                return (
                  <div key={m.model} style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
                    <div style={{ display: 'flex', justifyContent: 'space-between', gap: 12, fontSize: 'var(--launcher-font-subhead, 12px)' }}>
                      <span style={{ color: 'var(--launcher-text)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {m.model}
                      </span>
                      <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text-secondary)', flexShrink: 0 }}>
                        {metric === 'cost' ? formatUsd(m.costUsd) : formatTokensCompact(m.totalTokens)}
                      </span>
                    </div>
                    <div {...stylex.props(styles.barTrack)}>
                      <div
                        {...stylex.props(styles.barFill)}
                        style={{ width: `${pct}%`, backgroundColor: shade }}
                      />
                    </div>
                  </div>
                )
              })
            )}
          </div>

          <div {...stylex.props(styles.sectionCard)}>
            <span style={{ fontWeight: 500, color: 'var(--launcher-text)' }}>
              {t('usage.by_project')}
            </span>
            {providerProjects.length === 0 ? (
              <div {...stylex.props(styles.caption)}>{t('usage.no_activity_window')}</div>
            ) : (
              providerProjects.map(({ project, costUsd, totalTokens: projTokens }) => {
                const { name } = resolveProjectIdentity(project, projects, t, history.homeDir)
                const v = metric === 'cost' ? costUsd : projTokens
                const pct = maxProjVal > 0 ? Math.max(2, (v / maxProjVal) * 100) : 0
                return (
                  <div
                    key={project.path || 'other'}
                    style={{ display: 'flex', flexDirection: 'column', gap: 4 }}
                  >
                    <div style={{ display: 'flex', justifyContent: 'space-between', gap: 12, fontSize: 'var(--launcher-font-subhead, 12px)' }}>
                      <span style={{ color: 'var(--launcher-text)', overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                        {name}
                      </span>
                      <span {...stylex.props(styles.tabular)} style={{ color: 'var(--launcher-text-secondary)', flexShrink: 0 }}>
                        {metric === 'cost' ? formatUsd(costUsd) : formatTokensCompact(projTokens)}
                      </span>
                    </div>
                    <div {...stylex.props(styles.barTrack)}>
                      <div
                        {...stylex.props(styles.barFill)}
                        style={{ width: `${pct}%`, backgroundColor: shade }}
                      />
                    </div>
                  </div>
                )
              })
            )}
          </div>
        </>
      )}
    </div>
  )
}
