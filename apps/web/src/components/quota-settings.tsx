import * as stylex from '@stylexjs/stylex'
import type {
  BankedResets,
  DaemonSettings,
  PlanUsage,
  ProviderKind,
  ResetGrant,
} from '@launcher/client'
import {
  ALL_QUOTA_PROVIDERS,
  buildQuotaTimeLabels,
  displayPlanBalanceLabel,
  displayPlanBalanceUnit,
  displayPlanWindowLabel,
  formatLocalDateTime,
  formatQuotaAxisTick,
  formatResetLabel,
  formatSeriesValue,
  hasPlanQuota,
  orderedQuotaTabs,
  parseCustomQuotaRange,
  prepareQuotaView,
  quotaAxisHeightFraction,
  quotaPollIntervalSeconds,
  type PreparedQuotaView,
  type QuotaAnchor,
  type QuotaAxis,
} from '@launcher/client/quota'
import { useQuery, useQueryClient } from '@tanstack/react-query'
import { useEffect, useMemo, useRef, useState } from 'react'
import { useProviderProbes } from '@/hooks/use-daemon-data'
import { useAppearance } from '@/lib/appearance'
import { daemonKeys, fetchPlanUsage, loadQuotaHistory } from '@/lib/daemon-api'
import { daemonScopeKey } from '@/lib/connection'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { QUOTA_SERIES_DARK, QUOTA_SERIES_LIGHT } from '@/styles/themes'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, ProviderIcon, PROVIDERS } from './launcher-icon'
import { ActionMenu, Button, MenuChip, Skeleton, TextField } from './primitives'

type QuotaRangeState =
  | { kind: 'hours'; hours: 1 | 6 | 24 }
  | { kind: 'week' }
  | { kind: 'custom'; start: number; end: number }

const EMPTY_SAMPLES: never[] = []
const PRESET_RANGES: readonly QuotaRangeState[] = [
  { kind: 'hours', hours: 1 },
  { kind: 'hours', hours: 6 },
  { kind: 'hours', hours: 24 },
  { kind: 'week' },
]

const PLOT_INSET_Y = 20
const PLOT_INSET_X = 4

const styles = stylex.create({
  page: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 24,
    display: 'flex',
    justifyContent: 'center',
  },
  inner: {
    width: '100%',
    maxWidth: 1024,
    display: 'flex',
    flexDirection: 'column',
    gap: 16,
  },
  tabsRow: {
    width: '100%',
    display: 'flex',
    alignItems: 'center',
    gap: 4,
    flexWrap: 'wrap',
    paddingBottom: 10,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
  },
  tabBtn: {
    height: 30,
    paddingInline: 10,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: {
      default: 'transparent',
      ':focus-visible': colors.accent,
    },
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    color: colors.textSecondary,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    cursor: 'pointer',
    outline: 'none',
    transitionProperty: 'background-color, border-color, color, transform',
    transitionDuration: '120ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.97)',
    },
  },
  tabActive: {
    borderColor: colors.borderStrong,
    backgroundColor: colors.overlayStrong,
    color: colors.text,
    fontWeight: 500,
  },
  tabNoData: {
    color: colors.textTertiary,
    opacity: 0.7,
  },
  headerRow: {
    display: 'flex',
    alignItems: 'center',
    gap: 10,
    flexWrap: 'wrap',
  },
  titleGroup: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'baseline',
    gap: 8,
  },
  providerTitle: {
    fontSize: fonts.title,
    lineHeight: fonts.titleLine,
    fontWeight: 600,
    color: colors.text,
  },
  planBadge: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  customEditor: {
    display: 'flex',
    flexWrap: 'wrap',
    alignItems: 'flex-end',
    gap: 10,
  },
  fieldCol: {
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
    width: 170,
  },
  fieldLabel: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  statusText: {
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  warningText: {
    fontSize: fonts.subhead,
    color: colors.warning,
  },
  card: {
    width: '100%',
    minWidth: 0,
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.composer,
    paddingBlock: 16,
    paddingInline: 18,
    display: 'flex',
    flexDirection: 'column',
    gap: 12,
  },
  legendStrip: {
    display: 'flex',
    flexWrap: 'wrap',
    columnGap: 24,
    rowGap: 12,
    paddingBottom: 14,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
  },
  legendMetric: {
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },
  legendLabelRow: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 7,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  legendValue: {
    fontSize: fonts.pageTitle,
    lineHeight: fonts.pageTitleLine,
    fontWeight: 600,
    color: colors.text,
    fontVariantNumeric: 'tabular-nums',
  },
  legendStamp: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
  },
  plotShell: {
    width: '100%',
    display: 'flex',
    alignItems: 'flex-start',
    gap: 8,
  },
  yAxis: {
    flexShrink: 0,
    display: 'flex',
    flexDirection: 'column',
    justifyContent: 'space-between',
    textAlign: 'right',
    fontSize: fonts.caption,
    color: colors.textSecondary,
    fontVariantNumeric: 'tabular-nums',
  },
  plotColumn: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
  },
  plotSurface: {
    position: 'relative',
    width: '100%',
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
  timeRuler: {
    position: 'relative',
    width: '100%',
    height: 16,
    fontSize: fonts.caption,
    color: colors.textSecondary,
    fontVariantNumeric: 'tabular-nums',
  },
  readout: {
    position: 'absolute',
    top: 6,
    maxWidth: '50%',
    minWidth: 180,
    paddingBlock: 7,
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
  legendFootnote: {
    marginTop: 2,
    fontSize: fonts.caption,
    color: colors.textSecondary,
  },
  cadenceFooter: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
  },
  bankedBlock: {
    display: 'flex',
    flexDirection: 'column',
    gap: 8,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
  },
  rangeChip: {
    minWidth: 138,
    justifyContent: 'space-between',
  },
  grantRow: {
    display: 'flex',
    flexDirection: 'column',
    gap: 4,
    borderLeftWidth: 1,
    borderLeftStyle: 'solid',
    borderLeftColor: colors.borderStrong,
    paddingLeft: 10,
  },
})

function rangeLabel(
  range: QuotaRangeState,
  t: (key: string, params?: Record<string, string | number>) => string,
): string {
  if (range.kind === 'week') return t('usage.last_7_days')
  if (range.kind === 'custom') return t('quota.custom_range')
  if (range.hours === 1) return t('quota.last_hour')
  return t('quota.last_hours', { count: range.hours })
}

function rangeEquals(a: QuotaRangeState, b: QuotaRangeState): boolean {
  if (a.kind !== b.kind) return false
  if (a.kind === 'hours' && b.kind === 'hours') return a.hours === b.hours
  if (a.kind === 'custom' && b.kind === 'custom') return a.start === b.start && a.end === b.end
  return true
}

function rangeBounds(range: QuotaRangeState, nowSec: number): [number, number] {
  if (range.kind === 'hours') return [nowSec - range.hours * 3_600, nowSec]
  if (range.kind === 'week') return [nowSec - 7 * 86_400, nowSec]
  return [range.start, range.end]
}

function MarkerShape({
  cx,
  cy,
  r = 3.5,
  color,
  styleIndex,
}: {
  cx: number
  cy: number
  r?: number
  color: string
  styleIndex: number
}) {
  const shape = styleIndex % 4
  if (shape === 0) {
    return <circle cx={cx} cy={cy} r={r} fill={color} />
  }
  if (shape === 1) {
    return <rect x={cx - r} y={cy - r} width={r * 2} height={r * 2} fill={color} />
  }
  if (shape === 2) {
    const pts = `${cx},${cy - r} ${cx + r},${cy} ${cx},${cy + r} ${cx - r},${cy}`
    return <polygon points={pts} fill={color} />
  }
  const pts = `${cx},${cy - r} ${cx + r},${cy + r} ${cx - r},${cy + r}`
  return <polygon points={pts} fill={color} />
}

function SeriesKeyGlyph({ styleIndex, color }: { styleIndex: number; color: string }) {
  return (
    <svg width={19} height={10} style={{ flexShrink: 0 }} aria-hidden="true">
      <rect x={0} y={4} width={19} height={2} rx={1} fill={color} />
      <MarkerShape cx={9.5} cy={5} r={3.5} color={color} styleIndex={styleIndex} />
    </svg>
  )
}

function AxisRuler({
  axis,
  height,
}: {
  axis: QuotaAxis
  height: number
}) {
  return (
    <div
      {...stylex.props(styles.yAxis)}
      style={{
        height,
        paddingTop: PLOT_INSET_Y - 8,
        paddingBottom: PLOT_INSET_Y - 8,
      }}
    >
      {[4, 3, 2, 1, 0].map((step) => {
        let label = formatQuotaAxisTick(axis, step)
        if (step === 4 && axis.currency) {
          label = `${label} ${axis.currency}`
        }
        return (
          <div
            key={step}
            style={{
              height: 16,
              display: 'flex',
              alignItems: 'center',
              justifyContent: 'flex-end',
              whiteSpace: 'nowrap',
            }}
          >
            {label}
          </div>
        )
      })}
    </div>
  )
}

function QuotaPlot({
  prepared,
  palette,
  height,
  provider,
}: {
  prepared: PreparedQuotaView
  palette: readonly string[]
  height: number
  provider: ProviderKind
}) {
  const { t } = useI18n()
  const surfaceRef = useRef<HTMLDivElement>(null)
  const [width, setWidth] = useState(720)
  const [selectedAt, setSelectedAt] = useState<number | null>(null)

  useEffect(() => {
    const el = surfaceRef.current
    if (!el || typeof ResizeObserver === 'undefined') return
    const update = () => {
      const w = el.clientWidth
      if (w > 60) setWidth(w)
    }
    update()
    const ro = new ResizeObserver(update)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])

  const innerW = Math.max(10, width - 2 * PLOT_INSET_X)
  const innerH = Math.max(10, height - 2 * PLOT_INSET_Y)
  const span = Math.max(1, prepared.end - prepared.start)

  const xOf = (at: number) => PLOT_INSET_X + ((at - prepared.start) / span) * innerW
  const yOf = (fraction: number) => PLOT_INSET_Y + (1 - fraction) * innerH

  const selectedIndex = useMemo(() => {
    if (selectedAt === null) return null
    const idx = prepared.observations.findIndex((o) => o.at === selectedAt)
    return idx >= 0 ? idx : null
  }, [prepared.observations, selectedAt])

  const timeLabels = useMemo(
    () => buildQuotaTimeLabels(prepared.start, prepared.end),
    [prepared.start, prepared.end],
  )

  const geometry = useMemo(() => {
    const pxX = (at: number) => PLOT_INSET_X + ((at - prepared.start) / span) * innerW
    const pxY = (fraction: number) => PLOT_INSET_Y + (1 - fraction) * innerH
    const lines: Array<{ styleIndex: number; d: string }> = []
    const gaps: Array<{ styleIndex: number; d: string }> = []
    const dots: Array<{ styleIndex: number; x: number; y: number }> = []
    let wash: { styleIndex: number; d: string } | null = null
    const bottomY = PLOT_INSET_Y + innerH

    for (let sIdx = 0; sIdx < prepared.series.length; sIdx += 1) {
      const series = prepared.series[sIdx]!
      const axis = prepared.axes[series.axis]!
      const lineParts: string[] = []
      const washParts: string[] = []
      let prevEnd: [number, number] | null = null

      let runStart = 0
      while (runStart < series.points.length) {
        let runEnd = runStart + 1
        while (runEnd < series.points.length && !series.points[runEnd]!.gap) {
          runEnd += 1
        }
        const run = series.points.slice(runStart, runEnd)
        const firstPt = run[0]!
        const lastPt = run[run.length - 1]!
        const firstX = pxX(firstPt.at)
        const firstY = pxY(quotaAxisHeightFraction(axis, firstPt.value))
        const lastX = pxX(lastPt.at)
        const lastY = pxY(quotaAxisHeightFraction(axis, lastPt.value))

        if (prevEnd) {
          gaps.push({
            styleIndex: series.styleIndex,
            d: `M${prevEnd[0].toFixed(2)},${prevEnd[1].toFixed(2)} L${firstX.toFixed(2)},${firstY.toFixed(2)}`,
          })
        }
        prevEnd = [lastX, lastY]

        if (run.length === 1) {
          dots.push({ styleIndex: series.styleIndex, x: firstX, y: firstY })
        } else {
          const segStart = `M${firstX.toFixed(2)},${firstY.toFixed(2)}`
          lineParts.push(segStart)
          if (sIdx === 0) washParts.push(segStart)

          for (let i = 0; i < run.length - 1; i += 1) {
            const a = run[i]!
            const b = run[i + 1]!
            const ax = pxX(a.at)
            const ay = pxY(quotaAxisHeightFraction(axis, a.value))
            const bx = pxX(b.at)
            const by = pxY(quotaAxisHeightFraction(axis, b.value))
            let cmd: string
            if (a.value === b.value || run.length === 2) {
              cmd = `L${bx.toFixed(2)},${by.toFixed(2)}`
            } else {
              const dx = (bx - ax) / 3
              const dy = ((b.at - a.at) * innerH) / 3
              const c1x = ax + dx
              const c1y = ay - a.slope * dy
              const c2x = bx - dx
              const c2y = by + b.slope * dy
              cmd = `C${c1x.toFixed(2)},${c1y.toFixed(2)} ${c2x.toFixed(2)},${c2y.toFixed(2)} ${bx.toFixed(2)},${by.toFixed(2)}`
            }
            lineParts.push(cmd)
            if (sIdx === 0) washParts.push(cmd)
          }
          if (sIdx === 0) {
            washParts.push(
              `L${lastX.toFixed(2)},${bottomY.toFixed(2)}`,
              `L${firstX.toFixed(2)},${bottomY.toFixed(2)}`,
              'Z',
            )
          }
        }
        runStart = runEnd
      }

      if (lineParts.length > 0) {
        lines.push({ styleIndex: series.styleIndex, d: lineParts.join(' ') })
      }
      if (sIdx === 0 && washParts.length > 0) {
        wash = { styleIndex: series.styleIndex, d: washParts.join(' ') }
      }
    }

    return { lines, gaps, dots, wash }
  }, [prepared, span, innerW, innerH])

  const selectedObs =
    selectedIndex !== null ? prepared.observations[selectedIndex] ?? null : null
  const selectedFraction = selectedObs
    ? Math.max(0, Math.min(1, (selectedObs.at - prepared.start) / span))
    : 0

  // Compute non-overlapping time ruler positions matching desktop `time_ruler`.
  const visibleTicks = useMemo(() => {
    const count = timeLabels.length
    if (count < 2) return []
    const last = count - 1
    const estCharW = 6.5
    const maxW = timeLabels.reduce((acc, s) => Math.max(acc, s.length * estCharW), 0)
    const clearance = 16
    const step = Math.max(1, Math.ceil(((maxW + clearance) * last) / Math.max(1, innerW)))
    const lastW = timeLabels[last]!.length * estCharW
    const lastLeft = innerW - lastW
    let occupied = -clearance
    const out: Array<{ label: string; left: number }> = []
    for (let i = 0; i < count; i += 1) {
      if (i !== last && i % step !== 0) continue
      const label = timeLabels[i]!
      const labelW = label.length * estCharW
      if (labelW > innerW) continue
      const offset = Math.max(0, Math.min(innerW - labelW, (innerW * i) / last - labelW * 0.5))
      if (offset < occupied + clearance) continue
      if (i > 0 && i < last && offset + labelW + clearance > lastLeft) continue
      occupied = offset + labelW
      out.push({ label, left: PLOT_INSET_X + offset })
    }
    return out
  }, [timeLabels, innerW])

  const gradientId = `quota-wash-${provider}`

  const handleMouseMove = (e: React.MouseEvent<HTMLDivElement>) => {
    const rect = e.currentTarget.getBoundingClientRect()
    const px = e.clientX - rect.left
    const py = e.clientY - rect.top
    const radius = 8
    let bestAt: number | null = null
    let bestDistSq = radius * radius
    for (const obs of prepared.observations) {
      const ox = xOf(obs.at)
      if (ox < px - radius) continue
      if (ox > px + radius) break
      for (const item of obs.values) {
        const s = prepared.series[item.seriesIndex]
        if (!s) continue
        const axis = prepared.axes[s.axis]!
        const oy = yOf(quotaAxisHeightFraction(axis, item.value))
        const dx = ox - px
        const dy = oy - py
        const dSq = dx * dx + dy * dy
        if (dSq <= bestDistSq) {
          bestDistSq = dSq
          bestAt = obs.at
        }
      }
    }
    setSelectedAt(bestAt)
  }

  return (
    <div {...stylex.props(styles.plotShell)}>
      {prepared.axes[0] ? <AxisRuler axis={prepared.axes[0]} height={height} /> : null}

      <div {...stylex.props(styles.plotColumn)}>
        <div
          ref={surfaceRef}
          tabIndex={0}
          role="img"
          aria-label={t('settings.quota')}
          {...stylex.props(styles.plotSurface)}
          style={{ height }}
          onMouseMove={handleMouseMove}
          onMouseLeave={() => setSelectedAt(null)}
          onBlur={() => setSelectedAt(null)}
          onKeyDown={(e) => {
            if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return
            const obs = prepared.observations
            if (obs.length === 0) return
            const last = obs.length - 1
            if (e.key === 'ArrowLeft') {
              e.preventDefault()
              const next = selectedIndex === null ? last : Math.max(0, selectedIndex - 1)
              setSelectedAt(obs[next]!.at)
            } else if (e.key === 'ArrowRight') {
              e.preventDefault()
              const next = selectedIndex === null ? 0 : Math.min(last, selectedIndex + 1)
              setSelectedAt(obs[next]!.at)
            } else if (e.key === 'Home') {
              e.preventDefault()
              setSelectedAt(obs[0]!.at)
            } else if (e.key === 'End') {
              e.preventDefault()
              setSelectedAt(obs[last]!.at)
            } else if (e.key === 'Escape' && selectedAt !== null) {
              e.preventDefault()
              setSelectedAt(null)
            }
          }}
        >
          <svg width={width} height={height} style={{ display: 'block' }}>
            {geometry.wash ? (
              <defs>
                <linearGradient id={gradientId} x1="0" y1="0" x2="0" y2="1">
                  <stop
                    offset="0%"
                    stopColor={palette[geometry.wash.styleIndex % palette.length]}
                    stopOpacity={0.14}
                  />
                  <stop
                    offset="100%"
                    stopColor={palette[geometry.wash.styleIndex % palette.length]}
                    stopOpacity={0.012}
                  />
                </linearGradient>
              </defs>
            ) : null}

            {[0, 1, 2, 3, 4].map((tick) => {
              const y = PLOT_INSET_Y + (tick * innerH) / 4
              return (
                <line
                  key={tick}
                  x1={PLOT_INSET_X}
                  x2={PLOT_INSET_X + innerW}
                  y1={y}
                  y2={y}
                  stroke="var(--launcher-border)"
                  strokeWidth={1}
                />
              )
            })}

            {geometry.wash ? (
              <path d={geometry.wash.d} fill={`url(#${gradientId})`} />
            ) : null}

            {geometry.gaps.map((g, i) => (
              <path
                key={`gap-${i}`}
                d={g.d}
                fill="none"
                stroke={palette[g.styleIndex % palette.length]}
                strokeOpacity={0.65}
                strokeWidth={1.5}
                strokeDasharray="4 4"
              />
            ))}

            {geometry.lines.map((l) => (
              <path
                key={`line-${l.styleIndex}`}
                d={l.d}
                fill="none"
                stroke={palette[l.styleIndex % palette.length]}
                strokeWidth={2.25}
                strokeLinecap="round"
                strokeLinejoin="round"
              />
            ))}

            {geometry.dots.map((d, i) => (
              <MarkerShape
                key={`dot-${i}`}
                cx={d.x}
                cy={d.y}
                r={3.5}
                color={palette[d.styleIndex % palette.length]!}
                styleIndex={d.styleIndex}
              />
            ))}

            {selectedObs ? (
              <>
                <line
                  x1={xOf(selectedObs.at)}
                  x2={xOf(selectedObs.at)}
                  y1={PLOT_INSET_Y}
                  y2={PLOT_INSET_Y + innerH}
                  stroke="var(--launcher-text-tertiary)"
                  strokeOpacity={0.55}
                  strokeWidth={1}
                />
                {selectedObs.values.map((item) => {
                  const s = prepared.series[item.seriesIndex]
                  if (!s) return null
                  const axis = prepared.axes[s.axis]!
                  const cx = xOf(selectedObs.at)
                  const cy = yOf(quotaAxisHeightFraction(axis, item.value))
                  const color = palette[s.styleIndex % palette.length]!
                  return (
                    <g key={`sel-${s.id}`}>
                      <circle cx={cx} cy={cy} r={8} fill={color} fillOpacity={0.16} />
                      <circle cx={cx} cy={cy} r={5} fill="var(--launcher-composer)" />
                      <MarkerShape cx={cx} cy={cy} r={3.5} color={color} styleIndex={s.styleIndex} />
                    </g>
                  )
                })}
              </>
            ) : null}
          </svg>

          {selectedObs ? (
            <div
              {...stylex.props(styles.readout)}
              style={
                selectedFraction <= 0.5
                  ? { left: `calc(${(selectedFraction * 100).toFixed(2)}% + 12px)` }
                  : { right: `calc(${((1 - selectedFraction) * 100).toFixed(2)}% + 12px)` }
              }
            >
              <div style={{ color: 'var(--launcher-text-secondary)' }}>
                {t('quota.measured', {
                  time: formatLocalDateTime(selectedObs.at, '%Y-%m-%d %H:%M:%S'),
                })}
              </div>
              {selectedObs.values.map((item) => {
                const s = prepared.series[item.seriesIndex]
                if (!s) return null
                const color = palette[s.styleIndex % palette.length]!
                return (
                  <div key={s.id} {...stylex.props(styles.readoutRow)}>
                    <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, color: 'var(--launcher-text-secondary)' }}>
                      <SeriesKeyGlyph styleIndex={s.styleIndex} color={color} />
                      <span>{s.label}</span>
                    </span>
                    <span style={{ fontWeight: 600, color: 'var(--launcher-text)', flexShrink: 0 }}>
                      {formatSeriesValue(s, item.value)}
                    </span>
                  </div>
                )
              })}
            </div>
          ) : null}
        </div>

        <div {...stylex.props(styles.timeRuler)}>
          {visibleTicks.map((tick, i) => (
            <span
              key={`${tick.label}-${i}`}
              style={{ position: 'absolute', left: tick.left, top: 0, whiteSpace: 'nowrap' }}
            >
              {tick.label}
            </span>
          ))}
        </div>
      </div>

      {prepared.axes.slice(1).map((axis, idx) => (
        <AxisRuler key={`${axis.currency ?? 'pct'}-${idx}`} axis={axis} height={height} />
      ))}
    </div>
  )
}

function ResetGrantRow({ grant }: { grant: ResetGrant }) {
  const { t } = useI18n()
  const name = grant.title || t('quota.reset_grant')
  const stamp = (at: number | null | undefined) =>
    at ? formatLocalDateTime(at, '%Y-%m-%d %H:%M') || null : null
  const granted = stamp(grant.grantedAt)
  const starts = stamp(grant.startsAt)
  const expires = stamp(grant.expiresAt)
  return (
    <div {...stylex.props(styles.grantRow)}>
      <div style={{ fontWeight: 600, color: 'var(--launcher-text)' }}>
        {grant.count > 1 ? `${name} × ${grant.count}` : name}
      </div>
      {grant.description ? <div>{grant.description}</div> : null}
      <div style={{ display: 'flex', flexWrap: 'wrap', columnGap: 16, rowGap: 3 }}>
        {granted ? <span>{t('quota.granted_at', { time: granted })}</span> : null}
        {starts ? <span>{t('quota.starts_at', { time: starts })}</span> : null}
        <span>
          {expires ? t('quota.expires_at', { time: expires }) : t('quota.expiry_unspecified')}
        </span>
      </div>
    </div>
  )
}

function BankedResetsBlock({ at, reset }: { at: number; reset: BankedResets }) {
  const { t } = useI18n()
  const grants = reset.grants ?? []
  const listed = grants.reduce((acc, g) => acc + g.count, 0)
  return (
    <div {...stylex.props(styles.bankedBlock)}>
      <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 10 }}>
        <span style={{ fontWeight: 600, color: 'var(--launcher-text)' }}>
          {t('quota.banked', { provider: reset.source, count: reset.count })}
        </span>
        {reset.usableNow !== null && reset.usableNow !== undefined ? (
          <span>{t('quota.usable_now', { count: reset.usableNow })}</span>
        ) : null}
        <span>{t('quota.measured', { time: formatLocalDateTime(at, '%m-%d %H:%M') })}</span>
      </div>
      {reset.count > 0 ? (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
          {grants.map((grant, idx) => (
            <ResetGrantRow key={idx} grant={grant} />
          ))}
          {listed < reset.count ? (
            <div>{t('quota.grants_missing', { count: reset.count - listed })}</div>
          ) : null}
        </div>
      ) : null}
    </div>
  )
}

function AnchorCard({
  anchor,
  nowSec,
  palette,
  eastAsian,
}: {
  anchor: QuotaAnchor
  nowSec: number
  palette: readonly string[]
  eastAsian: boolean
}) {
  const { t } = useI18n()
  const windowCount = anchor.usage.windows.length
  return (
    <div {...stylex.props(styles.card)}>
      <div style={{ fontSize: 'var(--launcher-font-subhead, 12px)', color: 'var(--launcher-text-secondary)' }}>
        {t('quota.last_observed', {
          time: formatLocalDateTime(anchor.at, '%Y-%m-%d %H:%M'),
        })}
      </div>
      {windowCount > 0 || (anchor.usage.balances?.length ?? 0) > 0 ? (
        <div style={{ display: 'flex', flexWrap: 'wrap', columnGap: 24, rowGap: 12 }}>
          {anchor.usage.windows.map((win, idx) => {
            const color = palette[idx % palette.length]!
            const remaining = Math.max(0, Math.min(100, 100 - win.percent))
            const reset =
              win.resetsAt && win.resetsAt > nowSec
                ? formatResetLabel(win.resetsAt, nowSec, t, eastAsian)
                : null
            return (
              <div key={win.id || idx} {...stylex.props(styles.legendMetric)}>
                <div {...stylex.props(styles.legendLabelRow)}>
                  <SeriesKeyGlyph styleIndex={idx} color={color} />
                  <span>{displayPlanWindowLabel(win, t)}</span>
                </div>
                <div {...stylex.props(styles.legendValue)}>{remaining.toFixed(0)}%</div>
                {reset ? <div {...stylex.props(styles.legendStamp)}>{reset}</div> : null}
              </div>
            )
          })}
          {(anchor.usage.balances ?? []).map((bal, idx) => {
            const si = windowCount + idx
            const color = palette[si % palette.length]!
            return (
              <div key={`${bal.currency}-${idx}`} {...stylex.props(styles.legendMetric)}>
                <div {...stylex.props(styles.legendLabelRow)}>
                  <SeriesKeyGlyph styleIndex={si} color={color} />
                  <span>{displayPlanBalanceLabel(bal, t)}</span>
                </div>
                <div {...stylex.props(styles.legendValue)}>
                  {bal.remaining.toFixed(2)} {displayPlanBalanceUnit(bal, t)}
                </div>
              </div>
            )
          })}
        </div>
      ) : null}
      {(anchor.usage.bankedResets ?? []).map((reset, idx) => (
        <BankedResetsBlock key={idx} at={anchor.at} reset={reset} />
      ))}
    </div>
  )
}

function unconfiguredHintKey(provider: ProviderKind): string {
  switch (provider) {
    case 'openCode':
      return 'quota.no_go'
    case 'pi':
      return 'quota.no_pi'
    case 'fx':
      return 'quota.no_fx'
    case 'deepSeek':
      return 'quota.no_deepseek'
    default:
      return 'quota.no_account'
  }
}

export function QuotaSettings({
  settings,
  initialProvider,
  onOpenFullQuota,
}: {
  settings: DaemonSettings | undefined
  initialProvider?: ProviderKind
  onOpenFullQuota?: () => void
}) {
  const { t, locale } = useI18n()
  const eastAsian = locale === 'zh-CN' || locale === 'ja'
  const { resolved } = useAppearance()
  const { client, config } = useDaemon()
  const queryClient = useQueryClient()
  const catalog = useProviderProbes(true)

  const disabledSet = useMemo(
    () => new Set(settings?.disabled_providers ?? []),
    [settings?.disabled_providers],
  )
  const enabledProviders = useMemo(
    () =>
      ALL_QUOTA_PROVIDERS.filter(
        (p) => !disabledSet.has(p) && catalog.data[p]?.installed === true,
      ),
    [disabledSet, catalog.data],
  )

  const [selectedOverride, setSelectedOverride] = useState<ProviderKind | null>(null)
  const [range, setRange] = useState<QuotaRangeState>({ kind: 'week' })
  const [customEditor, setCustomEditor] = useState<{
    start: string
    end: string
    invalid: boolean
  } | null>(null)
  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1_000))
  const [refreshingAll, setRefreshingAll] = useState(false)
  const [refreshErrorState, setRefreshErrorState] = useState<{
    address: string | null
    provider: ProviderKind
    message: string
  } | null>(null)
  const [plotHeight, setPlotHeight] = useState(320)
  const tabRefs = useRef<Partial<Record<ProviderKind, HTMLButtonElement | null>>>({})

  useEffect(() => {
    const updateHeight = () => {
      setPlotHeight(Math.round(Math.max(265, Math.min(480, window.innerHeight * 0.44))))
    }
    updateHeight()
    window.addEventListener('resize', updateHeight)
    return () => window.removeEventListener('resize', updateHeight)
  }, [])

  useEffect(() => {
    const timer = window.setInterval(() => setNowSeconds(Math.floor(Date.now() / 1_000)), 30_000)
    return () => window.clearInterval(timer)
  }, [])

  // Fast initial history lookup for the dashboard so we know `providersWithData`
  // before choosing the default tab and firing any live CLI/HTTP quota probe.
  const bootstrapProvider = !initialProvider ? (enabledProviders[0] ?? null) : null
  const instance = (provider: ProviderKind | null) =>
    provider ? catalog.data[provider]?.instance_id ?? null : null
  const scopeKey = daemonScopeKey(config)
  const bootstrapHistoryQuery = useQuery({
    queryKey: [...daemonKeys.quotaHistory(
      scopeKey,
      bootstrapProvider ?? 'claude',
    ), instance(bootstrapProvider)],
    queryFn: () => loadQuotaHistory(client!, bootstrapProvider!),
    enabled: Boolean(client && config && bootstrapProvider),
  })

  // Track which providers have persisted observations via daemon's `providersWithData`,
  // merging both bootstrap and active tab history (plus sample fallback for older daemons).
  const activeHistoryProvider =
    initialProvider ??
    (selectedOverride && enabledProviders.includes(selectedOverride) ? selectedOverride : null)

  const hasObservationsMap = useMemo(() => {
    const map = new Map<ProviderKind, boolean>()
    const list = bootstrapHistoryQuery.data?.providersWithData
    if (list) {
      const set = new Set(list)
      for (const p of enabledProviders) {
        map.set(p, set.has(p))
      }
    } else if (bootstrapHistoryQuery.data && bootstrapProvider) {
      const hasAny = bootstrapHistoryQuery.data.samples.some(
        (s) => s.usage != null && hasPlanQuota(s.usage),
      )
      map.set(bootstrapProvider, hasAny)
    }
    return map
  }, [bootstrapHistoryQuery.data, bootstrapProvider, enabledProviders])

  const orderedTabs = useMemo(
    () => orderedQuotaTabs(enabledProviders, hasObservationsMap),
    [enabledProviders, hasObservationsMap],
  )

  // Single canonical provider shared by the UI and both RPC queries so the
  // active tab/heading can never diverge from the queried history/live probe.
  const effectiveProvider: ProviderKind | null =
    activeHistoryProvider ?? (orderedTabs[0] ?? null)

  const historyQuery = useQuery({
    queryKey: [...daemonKeys.quotaHistory(
      scopeKey,
      effectiveProvider ?? 'claude',
    ), instance(effectiveProvider)],
    queryFn: () => loadQuotaHistory(client!, effectiveProvider!),
    enabled: Boolean(client && config && effectiveProvider),
  })

  // Merge fresher `providersWithData` from `historyQuery` when available.
  const effectiveHasObservationsMap = useMemo(() => {
    const list = historyQuery.data?.providersWithData
    if (!list) return hasObservationsMap
    const map = new Map<ProviderKind, boolean>()
    const set = new Set(list)
    for (const p of enabledProviders) {
      map.set(p, set.has(p))
    }
    return map
  }, [historyQuery.data?.providersWithData, hasObservationsMap, enabledProviders])

  const displayTabs = useMemo(
    () => orderedQuotaTabs(enabledProviders, effectiveHasObservationsMap),
    [enabledProviders, effectiveHasObservationsMap],
  )

  // Wait for the fast initial quota history lookup on the dashboard before
  // firing the live probe so we don't probe enabledProviders[0] when another
  // provider is promoted to the first tab via `providersWithData`.
  const providerSelectionResolved =
    Boolean(initialProvider) || selectedOverride !== null || bootstrapHistoryQuery.isFetched

  const activeVersion = effectiveProvider
    ? (catalog.data[effectiveProvider]?.version ?? null)
    : null
  const activeInstalled = effectiveProvider
    ? catalog.data[effectiveProvider]?.installed === true
    : false
  const activeEnabled = effectiveProvider
    ? activeInstalled && !disabledSet.has(effectiveProvider)
    : false

  const liveQuery = useQuery({
    queryKey: [...daemonKeys.planUsage(
      scopeKey,
      effectiveProvider ?? 'claude',
    ), instance(effectiveProvider)],
    queryFn: () => fetchPlanUsage(client!, effectiveProvider!, settings!, activeVersion, false),
    enabled: Boolean(
      client &&
        config &&
        settings &&
        effectiveProvider &&
        activeEnabled &&
        providerSelectionResolved,
    ),
  })

  const refreshError =
    refreshErrorState &&
    refreshErrorState.address === (config ? scopeKey : null) &&
    refreshErrorState.provider === effectiveProvider
      ? refreshErrorState.message
      : null

  // Keep effectiveEnd >= newest sample timestamp so freshly arrived QuotaUpdated
  // readings appear immediately without waiting up to 30s.
  const samples = historyQuery.data?.samples ?? EMPTY_SAMPLES
  const latestSampleAt = samples.length > 0 ? samples[samples.length - 1]!.at : 0
  const effectiveNow = Math.max(nowSeconds, latestSampleAt)

  const prepared = useMemo(() => {
    const [startSec, endSec] = rangeBounds(range, effectiveNow)
    return prepareQuotaView(
      samples,
      startSec,
      endSec,
      quotaPollIntervalSeconds(effectiveProvider ?? 'claude'),
      t,
    )
  }, [samples, range, effectiveNow, effectiveProvider, t])

  // Mirror latest persisted sample as planUsage fallback while live probe is pending.
  const effectivePlan: PlanUsage | null | undefined = useMemo(() => {
    if (liveQuery.data !== undefined) return liveQuery.data
    for (let i = samples.length - 1; i >= 0; i -= 1) {
      if (samples[i]!.usage) return samples[i]!.usage
    }
    return undefined
  }, [liveQuery.data, samples])

  const statusMessage = useMemo(() => {
    if (!effectiveProvider) return null
    if (liveQuery.isError || refreshError) return t('quota.failed')
    if (liveQuery.isSuccess && liveQuery.data === null) {
      return t(unconfiguredHintKey(effectiveProvider))
    }
    if (effectivePlan === undefined) return t('quota.waiting')
    if (effectivePlan !== null && !hasPlanQuota(effectivePlan)) return t('quota.no_values')
    return null
  }, [effectiveProvider, liveQuery.isError, liveQuery.isSuccess, liveQuery.data, refreshError, effectivePlan, t])

  const seriesPalette = resolved === 'dark' ? QUOTA_SERIES_DARK : QUOTA_SERIES_LIGHT
  const embedded = Boolean(initialProvider)

  async function handleRefresh() {
    if (!client || !settings || !effectiveProvider) return
    setRefreshErrorState(null)
    setNowSeconds(Math.floor(Date.now() / 1_000))
    setRefreshingAll(true)
    try {
      if (embedded) {
        if (activeEnabled) {
          await fetchPlanUsage(client, effectiveProvider, settings, activeVersion, true)
        }
      } else {
        // Mirror desktop: force-refresh active provider first, then all other enabled providers.
        const order = [
          effectiveProvider,
          ...enabledProviders.filter((p) => p !== effectiveProvider),
        ]
        const results = await Promise.allSettled(
          order.map((p) =>
            fetchPlanUsage(client, p, settings, catalog.data[p]?.version ?? null, true),
          ),
        )
        const activeResult = results[0]
        if (activeResult?.status === 'rejected') {
          setRefreshErrorState({
            address: config ? scopeKey : null,
            provider: effectiveProvider,
            message:
              activeResult.reason instanceof Error
                ? activeResult.reason.message
                : String(activeResult.reason),
          })
        }
      }
      if (config) {
        await Promise.all([
          queryClient.invalidateQueries({
            queryKey: daemonKeys.provider(
              scopeKey,
              effectiveProvider,
              settings.provider_binary_overrides?.[effectiveProvider] ?? null,
            ),
          }),
          queryClient.invalidateQueries({
            queryKey: daemonKeys.quotaHistoryRoot(scopeKey),
          }),
          queryClient.invalidateQueries({
            queryKey: ['daemon', scopeKey, 'plan-usage'],
          }),
        ])
      }
    } catch (err) {
      setRefreshErrorState({
        address: config ? scopeKey : null,
        provider: effectiveProvider,
        message: err instanceof Error ? err.message : String(err),
      })
    } finally {
      setRefreshingAll(false)
    }
  }

  function openCustomEditor() {
    const [s, e] = rangeBounds(range, effectiveNow)
    setCustomEditor({
      start: formatLocalDateTime(s, '%Y-%m-%d %H:%M'),
      end: formatLocalDateTime(e, '%Y-%m-%d %H:%M'),
      invalid: false,
    })
  }

  function applyCustomRange() {
    if (!customEditor) return
    const parsed = parseCustomQuotaRange(customEditor.start, customEditor.end)
    if (!parsed) {
      setCustomEditor({ ...customEditor, invalid: true })
      return
    }
    setRange({ kind: 'custom', start: parsed.start, end: parsed.end })
    setCustomEditor(null)
  }

  const refreshPending = refreshingAll || historyQuery.isFetching || liveQuery.isFetching
  const refreshDisabled = embedded && !activeEnabled

  const body = !effectiveProvider ? (
    <div {...stylex.props(styles.statusText)}>
      {catalog.isPending ? t('common.checking') : t('models.no_providers_description')}
    </div>
  ) : (
    <>
      {!embedded ? (
        <div
          role="tablist"
          aria-label={t('settings.quota')}
          {...stylex.props(styles.tabsRow)}
        >
          {displayTabs.map((kind, idx) => {
            const meta = PROVIDERS.find((p) => p.id === kind)
            const selected = kind === effectiveProvider
            const noData = effectiveHasObservationsMap.get(kind) === false
            return (
              <button
                key={kind}
                ref={(el) => {
                  tabRefs.current[kind] = el
                }}
                type="button"
                role="tab"
                aria-selected={selected}
                tabIndex={selected ? 0 : -1}
                onClick={() => {
                  setSelectedOverride(kind)
                  setRefreshErrorState(null)
                }}
                onKeyDown={(e) => {
                  if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) return
                  let nextIdx: number | null = null
                  if (e.key === 'ArrowRight') nextIdx = (idx + 1) % displayTabs.length
                  else if (e.key === 'ArrowLeft')
                    nextIdx = (idx + displayTabs.length - 1) % displayTabs.length
                  else if (e.key === 'Home') nextIdx = 0
                  else if (e.key === 'End') nextIdx = displayTabs.length - 1
                  if (nextIdx !== null) {
                    e.preventDefault()
                    const nextKind = displayTabs[nextIdx]!
                    setSelectedOverride(nextKind)
                    setRefreshErrorState(null)
                    tabRefs.current[nextKind]?.focus()
                  }
                }}
                {...stylex.props(
                  styles.tabBtn,
                  selected && styles.tabActive,
                  noData && !selected && styles.tabNoData,
                )}
              >
                <ProviderIcon provider={kind} size="sm" />
                <span>{meta?.shortName ?? kind}</span>
                {noData ? <span aria-hidden="true">–</span> : null}
              </button>
            )
          })}
        </div>
      ) : null}

      <div {...stylex.props(styles.headerRow)}>
        <div {...stylex.props(styles.titleGroup)}>
          {!embedded ? (
            <span {...stylex.props(styles.providerTitle)}>
              {PROVIDERS.find((p) => p.id === effectiveProvider)?.name ?? effectiveProvider}
            </span>
          ) : null}
          {effectivePlan?.planLabel ? (
            <span {...stylex.props(styles.planBadge)}>{effectivePlan.planLabel}</span>
          ) : null}
        </div>

        <ActionMenu
          align="end"
          sections={[
            {
              items: [
                ...PRESET_RANGES.map((opt) => ({
                  id: rangeLabel(opt, t),
                  label: rangeLabel(opt, t),
                  selected: rangeEquals(opt, range),
                  onSelect: () => {
                    setRange(opt)
                    setCustomEditor(null)
                  },
                })),
                {
                  id: 'custom',
                  label: t('quota.custom_range'),
                  selected: range.kind === 'custom',
                  onSelect: openCustomEditor,
                },
              ],
            },
          ]}
          trigger={
            <MenuChip outlined xstyle={styles.rangeChip}>
              <span>{rangeLabel(range, t)}</span>
              <LauncherIcon name="chevronDown" size="xs" />
            </MenuChip>
          }
        />

        <Button
          variant="secondary"
          size="md"
          disabled={refreshDisabled || refreshPending}
          onClick={() => void handleRefresh()}
        >
          <LauncherIcon
            name={refreshPending ? 'loaderCircle' : 'rotateCw'}
            size="sm"
            spin={refreshPending}
          />
          <span>{refreshPending ? t('quota.refreshing') : t('common.refresh')}</span>
        </Button>

        {embedded && onOpenFullQuota ? (
          <Button variant="ghost" size="md" onClick={onOpenFullQuota}>
            <span>{t('provider_page.open_full_quota')}</span>
            <LauncherIcon name="arrowUpRight" size="xs" />
          </Button>
        ) : null}
      </div>

      {customEditor ? (
        <div
          {...stylex.props(styles.customEditor)}
          onKeyDown={(e) => {
            if (e.key === 'Escape') {
              e.stopPropagation()
              setCustomEditor(null)
            } else if (e.key === 'Enter') {
              e.preventDefault()
              applyCustomRange()
            }
          }}
        >
          <div {...stylex.props(styles.fieldCol)}>
            <span {...stylex.props(styles.fieldLabel)}>{t('quota.range_start')}</span>
            <TextField
              value={customEditor.start}
              onChange={(e) =>
                setCustomEditor({ ...customEditor, start: e.target.value, invalid: false })
              }
              placeholder="YYYY-MM-DD HH:MM"
            />
          </div>
          <div {...stylex.props(styles.fieldCol)}>
            <span {...stylex.props(styles.fieldLabel)}>{t('quota.range_end')}</span>
            <TextField
              value={customEditor.end}
              onChange={(e) =>
                setCustomEditor({ ...customEditor, end: e.target.value, invalid: false })
              }
              placeholder="YYYY-MM-DD HH:MM"
            />
          </div>
          <Button variant="secondary" size="md" onClick={applyCustomRange}>
            {t('quota.apply')}
          </Button>
          {customEditor.invalid ? (
            <div {...stylex.props(styles.warningText)} style={{ width: '100%' }}>
              {t('quota.invalid_range')}
            </div>
          ) : null}
        </div>
      ) : range.kind === 'custom' ? (
        <div {...stylex.props(styles.statusText)}>
          {formatLocalDateTime(range.start, '%Y-%m-%d %H:%M')} –{' '}
          {formatLocalDateTime(range.end, '%Y-%m-%d %H:%M')}
        </div>
      ) : null}

      {instance(effectiveProvider) ? (
        <div {...stylex.props(styles.statusText)}>
          {t('provider_page.instance', { id: instance(effectiveProvider)!.slice(0, 8) })}
          {' · '}
          {t(liveQuery.isSuccess && liveQuery.data && !refreshError
            ? 'provider_page.login_verified' : 'provider_page.login_unknown')}
        </div>
      ) : null}
      {statusMessage ? <div {...stylex.props(styles.statusText)}>{statusMessage}</div> : null}

      {liveQuery.isError ? (
        <div {...stylex.props(styles.warningText)}>
          {liveQuery.error instanceof Error ? liveQuery.error.message : String(liveQuery.error)}
        </div>
      ) : null}
      {historyQuery.isError ? (
        <div {...stylex.props(styles.warningText)}>
          {historyQuery.error instanceof Error
            ? historyQuery.error.message
            : String(historyQuery.error)}
        </div>
      ) : null}
      {refreshError && !liveQuery.isError ? (
        <div {...stylex.props(styles.warningText)}>{refreshError}</div>
      ) : null}

      {historyQuery.isPending ? (
        <div {...stylex.props(styles.card)}>
          <div style={{ display: 'flex', gap: 20 }}>
            <Skeleton height={16} width={120} />
            <Skeleton height={16} width={96} />
          </div>
          <Skeleton height={240} />
          <Skeleton height={12} width={210} />
        </div>
      ) : prepared.observations.length > 0 ? (
        <div {...stylex.props(styles.card)}>
          <div {...stylex.props(styles.legendStrip)}>
            {prepared.series.map((s) => {
              const latest = s.points[s.points.length - 1]!
              const color = seriesPalette[s.styleIndex % seriesPalette.length]!
              let stamp = t('quota.measured', {
                time: formatLocalDateTime(latest.at, '%m-%d %H:%M'),
              })
              if (s.reset && s.reset > effectiveNow) {
                stamp += ` · ${formatResetLabel(s.reset, effectiveNow, t, eastAsian)}`
              }
              return (
                <div key={s.id} {...stylex.props(styles.legendMetric)}>
                  <div {...stylex.props(styles.legendLabelRow)}>
                    <SeriesKeyGlyph styleIndex={s.styleIndex} color={color} />
                    <span>{s.label}</span>
                  </div>
                  <div {...stylex.props(styles.legendValue)}>
                    {formatSeriesValue(s, latest.value)}
                  </div>
                  <div {...stylex.props(styles.legendStamp)}>{stamp}</div>
                </div>
              )
            })}
          </div>

          <QuotaPlot
            key={effectiveProvider}
            prepared={prepared}
            palette={seriesPalette}
            height={plotHeight}
            provider={effectiveProvider}
          />

          <div {...stylex.props(styles.legendFootnote)}>{t('quota.legend')}</div>
        </div>
      ) : prepared.anchor ? (
        <AnchorCard
          anchor={prepared.anchor}
          nowSec={effectiveNow}
          palette={seriesPalette}
          eastAsian={eastAsian}
        />
      ) : !prepared.resets?.items.length ? (
        <div {...stylex.props(styles.statusText)}>{t('quota.empty')}</div>
      ) : null}

      {prepared.resets?.items.map((reset, idx) => (
        <BankedResetsBlock key={idx} at={prepared.resets!.at} reset={reset} />
      ))}

      <div {...stylex.props(styles.cadenceFooter)}>{t('quota.cadence')}</div>
    </>
  )

  if (embedded) {
    return <div style={{ display: 'flex', flexDirection: 'column', gap: 16 }}>{body}</div>
  }

  return (
    <div {...stylex.props(styles.page)}>
      <div {...stylex.props(styles.inner)}>{body}</div>
    </div>
  )
}
