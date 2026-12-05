import { areaY, crosshair, defineChart, lineY } from '@tanstack/charts'
import { decorative } from '@tanstack/charts/mark/decorative'
import { Chart } from '@tanstack/charts/react'
import { scaleLinear } from '@tanstack/charts/scales/linear'
import { tooltip } from '@tanstack/charts/tooltip'
import type { UsageHistory } from '@launcher/client'
import { scaleUtc } from 'd3-scale'
import { useI18n, type AppLocale } from '@/lib/i18n'

export type UsageMetric = 'cost' | 'tokens'

interface UsageChartRow {
  id: string
  date: Date
  provider: 'Claude Code' | 'Codex' | 'Antigravity'
  value: number
}

const CHART_PROVIDERS: ReadonlyArray<{
  key: string
  label: UsageChartRow['provider']
  index: number
  color: string
}> = [
  { key: 'claude', label: 'Claude Code', index: 0, color: '#d97757' },
  { key: 'codex', label: 'Codex', index: 1, color: 'var(--provider-codex)' },
  { key: 'antigravity', label: 'Antigravity', index: 2, color: 'var(--provider-antigravity)' },
]

export function UsageTrendChart({
  history,
  metric,
}: {
  history: UsageHistory
  metric: UsageMetric
}) {
  const { locale, t } = useI18n()
  const rows: UsageChartRow[] = history.daily.flatMap((day) => {
    const date = parseUsageDay(day.day)
    return CHART_PROVIDERS.map(({ key, label, index }) => {
      const entry = day.byProvider[index]
      return {
        id: `${key}-${day.day}`,
        date,
        provider: label,
        value: entry ? (metric === 'cost' ? entry.costUsd : entry.totalTokens) : 0,
      }
    })
  })

  const definition = defineChart({
    marks: [
      decorative(areaY(rows, {
        id: 'usage-area',
        x: 'date',
        y: 'value',
        z: 'provider',
        color: 'provider',
        key: 'id',
        fillOpacity: 0.1,
      })),
      lineY(rows, {
        id: 'usage-line',
        x: 'date',
        y: 'value',
        z: 'provider',
        color: 'provider',
        key: 'id',
        strokeWidth: 1.8,
      }),
      crosshair({
        x: { label: false, stroke: 'var(--text-ghost)', strokeOpacity: 0.7 },
        y: false,
      }),
    ],
    x: {
      scale: scaleUtc,
      axis: {
        line: false,
        ticks: {
          count: 3,
          size: 0,
          padding: 8,
          format: (value) => formatChartDay(value, locale),
        },
        tickLabels: { thin: { priority: 'ends', minGap: 24 }, fontSize: 10 },
      },
    },
    y: {
      scale: scaleLinear,
      nice: true,
      grid: true,
      axis: {
        line: false,
        ticks: {
          count: 4,
          size: 0,
          padding: 8,
          format: (value) => metric === 'cost'
            ? formatCompactMoney(value, locale)
            : formatCompactNumber(value, locale),
        },
        tickLabels: { fontSize: 10 },
      },
    },
    color: {
      domain: CHART_PROVIDERS.map((provider) => provider.label),
      range: CHART_PROVIDERS.map((provider) => provider.color),
    },
    focus: 'group-x',
    maxFocusDistance: Number.POSITIVE_INFINITY,
    tooltip,
  })

  if (!rows.length) {
    return (
      <div className="grid h-[188px] place-items-center text-[11.5px] text-[var(--text-tertiary)]">
        {t('usage.no_activity_window')}
      </div>
    )
  }

  return (
    <Chart
      ariaDescription={t('usage.chart_description', {
        metric: t(metric === 'cost' ? 'usage.cost' : 'usage.processed_tokens'),
      })}
      ariaLabel={t(metric === 'cost' ? 'usage.daily_cost' : 'usage.daily_processed_tokens')}
      className="launcher-usage-chart"
      definition={definition}
      height={188}
      initialWidth={640}
    />
  )
}

function parseUsageDay(day: string) {
  return new Date(`${day}T00:00:00Z`)
}

function formatChartDay(value: Date, locale: AppLocale) {
  return new Intl.DateTimeFormat(locale, { month: 'short', day: 'numeric', timeZone: 'UTC' }).format(value)
}

function formatCompactMoney(value: number, locale: AppLocale) {
  if (!value) return '$0'
  return new Intl.NumberFormat(locale, {
    style: 'currency',
    currency: 'USD',
    notation: value >= 1_000 ? 'compact' : 'standard',
    maximumFractionDigits: value < 10 ? 1 : 0,
  }).format(value)
}

function formatCompactNumber(value: number, locale: AppLocale) {
  if (!value) return '0'
  return new Intl.NumberFormat(locale, { notation: 'compact', maximumFractionDigits: 1 }).format(value)
}
