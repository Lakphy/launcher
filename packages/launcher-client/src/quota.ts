import type {
  BankedResets,
  PlanBalance,
  PlanUsage,
  PlanWindow,
  PlanWindowLabel,
  PlanWindowPeriod,
  ProviderKind,
  QuotaSample,
} from "./generated";

export type QuotaTranslator = (
  key: string,
  params?: Record<string, string | number>,
) => string;

const CLI_QUOTA_PROVIDERS = new Set<ProviderKind>([
  "grok",
  "amp",
  "ohMyPi",
  "antigravity",
]);

export function isCliQuotaProvider(provider: ProviderKind): boolean {
  return CLI_QUOTA_PROVIDERS.has(provider);
}

export function quotaPollIntervalSeconds(provider: ProviderKind): number {
  return isCliQuotaProvider(provider) ? 600 : 300;
}

export function hasPlanQuota(plan: PlanUsage | null | undefined): boolean {
  if (!plan) return false;
  return (
    plan.windows.length > 0 ||
    (plan.balances?.length ?? 0) > 0 ||
    (plan.bankedResets?.length ?? 0) > 0
  );
}

function displayPeriodLabel(period: PlanWindowPeriod, t: QuotaTranslator): string {
  switch (period.kind) {
    case "hours":
      return t("usage.hour_limit", { count: period.count });
    case "days":
      return t("usage.day_limit", { count: period.count });
    case "daily":
      return t("usage.daily_limit");
    case "weekly":
      return t("usage.weekly_limit");
    case "monthly":
      return t("usage.monthly_limit");
    case "usageLimit":
      return t("usage.usage_limit");
  }
}

export function displayPlanWindowLabelKind(
  kind: PlanWindowLabel,
  t: QuotaTranslator,
): string {
  let prefix: string | undefined;
  let body: string;
  switch (kind.kind) {
    case "period": {
      prefix = kind.prefix;
      const base = displayPeriodLabel(kind.period, t);
      if (kind.scope) {
        const suffix = t("usage.limit_suffix");
        const trimmed = suffix && base.endsWith(suffix)
          ? base.slice(0, -suffix.length)
          : base;
        body = t("usage.scoped_limit", { period: trimmed, name: kind.scope });
      } else {
        body = base;
      }
      break;
    }
    case "monthlyCode":
      body = t("quota.monthly_code");
      break;
    case "weeklyAllModels":
      prefix = kind.prefix;
      body = t("usage.weekly_all_models");
      break;
    case "weeklyModel":
      prefix = kind.prefix;
      body = t("usage.weekly_model", { model: kind.model });
      break;
    case "extraUsage":
      prefix = kind.prefix;
      body = t("quota.extra_usage");
      break;
  }
  return prefix ? `${prefix} · ${body}` : body;
}

export function displayPlanWindowLabel(
  window: PlanWindow,
  t: QuotaTranslator,
): string {
  if (window.labelKind) {
    return displayPlanWindowLabelKind(window.labelKind, t);
  }
  return window.label;
}

export function displayPlanBalanceLabel(
  balance: PlanBalance,
  t: QuotaTranslator,
): string {
  if (balance.currency === "credits" && balance.label === "Credit balance") {
    return t("quota.credit_balance");
  }
  if (balance.currency === "USD" && balance.label === "Cloud credits") {
    return t("quota.cloud_credits");
  }
  if (balance.label === "Granted balance") {
    return t("quota.granted_balance");
  }
  if (balance.label === "Topped-up balance") {
    return t("quota.topped_up_balance");
  }
  return balance.label;
}

export function displayPlanBalanceUnit(
  balance: PlanBalance,
  t: QuotaTranslator,
): string {
  return balance.currency === "credits" ? t("quota.credit_unit") : balance.currency;
}

export function formatPlanBalanceValue(
  balance: PlanBalance,
  t: QuotaTranslator,
): string {
  return `${balance.remaining.toFixed(2)} ${displayPlanBalanceUnit(balance, t)}`;
}

export function mergeLivePlanUsage(
  previous: PlanUsage | null | undefined,
  incoming: PlanUsage,
): PlanUsage {
  if (!previous) return incoming;
  const windows = [...incoming.windows];
  const existingKeys = new Set(
    windows.map((w) => (w.id && w.id.length > 0 ? w.id : w.label)),
  );
  for (const oldWindow of previous.windows) {
    const key = oldWindow.id && oldWindow.id.length > 0 ? oldWindow.id : oldWindow.label;
    if (!existingKeys.has(key)) {
      windows.push(oldWindow);
    }
  }
  return {
    planLabel: incoming.planLabel ?? previous.planLabel,
    windows,
    balances: incoming.balances?.length ? incoming.balances : previous.balances,
    bankedResets: incoming.bankedResets?.length
      ? incoming.bankedResets
      : previous.bankedResets,
  };
}

export interface QuotaReadingPoint {
  at: number;
  value: number;
  gap: boolean;
}

export interface QuotaSeries {
  styleIndex: number;
  axis: number;
  id: string;
  label: string;
  currency: string | null;
  points: QuotaReadingPoint[];
  reset: number | null;
  bounds: [number, number];
}

export interface QuotaAxis {
  currency: string | null;
  min: number;
  max: number;
}

export interface QuotaObservation {
  at: number;
  values: Array<{ seriesIndex: number; value: number }>;
}

export interface QuotaAnchor {
  at: number;
  usage: PlanUsage;
}

export interface PreparedQuotaView {
  start: number;
  end: number;
  series: QuotaSeries[];
  axes: QuotaAxis[];
  observations: QuotaObservation[];
  resets: { at: number; items: BankedResets[] } | null;
  /** Last retained reading strictly before `start` when the visible range is empty. */
  anchor: QuotaAnchor | null;
}

export function formatSeriesValue(series: Pick<QuotaSeries, "currency">, value: number): string {
  return series.currency ? `${value.toFixed(2)} ${series.currency}` : `${value.toFixed(0)}%`;
}

export function prepareQuotaView(
  samples: readonly QuotaSample[],
  start: number,
  end: number,
  cadenceSeconds: number,
  t: QuotaTranslator,
): PreparedQuotaView {
  let first = 0;
  while (first < samples.length && samples[first]!.at < start) first += 1;
  let pastEnd = first;
  while (pastEnd < samples.length && samples[pastEnd]!.at <= end) pastEnd += 1;
  const visible = samples.slice(first, pastEnd);

  let anchor: QuotaAnchor | null = null;
  for (let i = first - 1; i >= 0; i -= 1) {
    const candidate = samples[i]!;
    if (candidate.usage && hasPlanQuota(candidate.usage)) {
      anchor = { at: candidate.at, usage: candidate.usage };
      break;
    }
  }

  let resets: { at: number; items: BankedResets[] } | null = null;
  for (let i = visible.length - 1; i >= 0; i -= 1) {
    const sample = visible[i]!;
    if (sample.usage) {
      resets = { at: sample.at, items: sample.usage.bankedResets ?? [] };
      break;
    }
  }

  const series: QuotaSeries[] = [];
  const observations: QuotaObservation[] = [];
  const previous = new Map<string, { index: number; sampleIndex: number }>();

  for (let sampleIndex = 0; sampleIndex < visible.length; sampleIndex += 1) {
    const sample = visible[sampleIndex]!;
    const plan = sample.usage;
    if (!plan) continue;

    const values: Array<{ seriesIndex: number; value: number }> = [];
    const append = (
      id: string,
      label: string,
      currency: string | null,
      value: number,
      reset: number | null,
    ) => {
      if (!Number.isFinite(value)) return;
      let entry = previous.get(id);
      if (!entry) {
        const index = series.length;
        series.push({
          styleIndex: index,
          axis: 0,
          id,
          label,
          currency,
          points: [],
          reset,
          bounds: currency ? [0, 0] : [0, 100],
        });
        entry = { index, sampleIndex };
        previous.set(id, entry);
      }
      values.push({ seriesIndex: entry.index, value });
      const lane = series[entry.index]!;
      lane.label = label;
      lane.reset = reset;
      lane.bounds = [Math.min(lane.bounds[0], value), Math.max(lane.bounds[1], value)];

      const points = lane.points;
      const lastPoint = points[points.length - 1];
      const gap = Boolean(
        lastPoint &&
          (sampleIndex > entry.sampleIndex + 1 ||
            sample.at - lastPoint.at > cadenceSeconds + 75),
      );
      if (
        !gap &&
        points.length >= 2 &&
        !points[points.length - 1]!.gap &&
        points[points.length - 2]!.value === value &&
        points[points.length - 1]!.value === value
      ) {
        points.pop();
      }
      points.push({ at: sample.at, value, gap });
      entry.sampleIndex = sampleIndex;
    };

    for (const lane of plan.windows) {
      const id = lane.id && lane.id.length > 0 ? lane.id : lane.label;
      append(
        `limit:${id}`,
        displayPlanWindowLabel(lane, t),
        null,
        100 - lane.percent,
        lane.resetsAt,
      );
    }
    for (const balance of plan.balances ?? []) {
      append(
        `balance:${balance.currency}:${balance.label}`,
        displayPlanBalanceLabel(balance, t),
        displayPlanBalanceUnit(balance, t),
        balance.remaining,
        null,
      );
    }
    if (values.length > 0) {
      observations.push({ at: sample.at, values });
    }
  }

  series.sort((a, b) => {
    const aLast = a.points[a.points.length - 1]?.at ?? -Infinity;
    const bLast = b.points[b.points.length - 1]?.at ?? -Infinity;
    return bLast - aLast;
  });

  const axes: QuotaAxis[] = [];
  if (series.some((s) => s.currency === null)) {
    axes.push({ currency: null, min: 0, max: 100 });
  }
  for (const lane of series) {
    let axisIndex = axes.findIndex((axis) => axis.currency === lane.currency);
    if (axisIndex === -1) {
      axisIndex = axes.length;
      axes.push({ currency: lane.currency, min: 0, max: 0 });
    }
    lane.axis = axisIndex;
    const axis = axes[axisIndex]!;
    axis.min = Math.min(axis.min, lane.bounds[0]);
    axis.max = Math.max(axis.max, lane.bounds[1]);
  }
  for (const axis of axes) {
    if (axis.min === axis.max) {
      axis.max = axis.min + 1;
    }
  }

  const sortedIndex = new Array<number>(series.length);
  for (let i = 0; i < series.length; i += 1) {
    sortedIndex[series[i]!.styleIndex] = i;
  }
  for (const obs of observations) {
    for (const item of obs.values) {
      item.seriesIndex = sortedIndex[item.seriesIndex]!;
    }
  }

  return { start, end, series, axes, observations, resets, anchor };
}
