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
  /** Axis fractions per second within this uninterrupted run (monotone Fritsch–Carlson). */
  slope: number;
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

export const ALL_QUOTA_PROVIDERS: readonly ProviderKind[] = [
  "amp",
  "antigravity",
  "claude",
  "codex",
  "cursor",
  "deepSeek",
  "fx",
  "openCode",
  "grok",
  "kimi",
  "ohMyPi",
  "pi",
];

/**
 * Shape-preserving monotone cubic tangents (Fritsch–Carlson), matching
 * desktop `src/app/usage_page.rs::monotone_tangents`.
 */
export function monotoneTangents(points: ReadonlyArray<readonly [number, number]>): number[] {
  const count = points.length;
  if (count < 2) return [0];
  const slopes = new Array<number>(count - 1);
  for (let i = 0; i < count - 1; i += 1) {
    const dx = points[i + 1]![0] - points[i]![0];
    const dy = points[i + 1]![1] - points[i]![1];
    slopes[i] = dx === 0 ? 0 : dy / dx;
  }
  const tangents = new Array<number>(count).fill(0);
  tangents[0] = slopes[0]!;
  tangents[count - 1] = slopes[count - 2]!;
  for (let i = 1; i < count - 1; i += 1) {
    const prev = slopes[i - 1]!;
    const next = slopes[i]!;
    tangents[i] = prev * next <= 0 ? 0 : (prev + next) / 2;
  }
  for (let i = 0; i < count - 1; i += 1) {
    const slope = slopes[i]!;
    if (slope === 0) {
      tangents[i] = 0;
      tangents[i + 1] = 0;
      continue;
    }
    const a = tangents[i]! / slope;
    const b = tangents[i + 1]! / slope;
    const magnitude = a * a + b * b;
    if (magnitude > 9) {
      const scale = 3 / Math.sqrt(magnitude);
      tangents[i] = scale * a * slope;
      tangents[i + 1] = scale * b * slope;
    }
  }
  return tangents;
}

export function quotaAxisHeightFraction(axis: QuotaAxis, value: number): number {
  const span = axis.max - axis.min;
  if (span <= 0) return 0;
  return (value - axis.min) / span;
}

export function formatQuotaAxisTick(axis: QuotaAxis, step: number): string {
  const value = axis.min + ((axis.max - axis.min) * step) / 4;
  if (axis.currency === null) {
    return `${value.toFixed(0)}%`;
  }
  const stepSize = (axis.max - axis.min) / 4;
  const precision =
    stepSize > 0
      ? Math.max(0, Math.min(8, Math.trunc(1 - Math.floor(Math.log10(stepSize)))))
      : 2;
  return value.toFixed(precision);
}

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

export type LocalDateTimeFormat =
  | "%Y-%m-%d %H:%M"
  | "%Y-%m-%d %H:%M:%S"
  | "%m-%d %H:%M"
  | "%H:%M:%S"
  | "%H:%M"
  | "%m-%d";

export function formatLocalDateTime(atSeconds: number, format: LocalDateTimeFormat): string {
  if (!Number.isFinite(atSeconds)) return "";
  const d = new Date(atSeconds * 1_000);
  if (Number.isNaN(d.getTime())) return "";
  const Y = d.getFullYear();
  const M = pad2(d.getMonth() + 1);
  const D = pad2(d.getDate());
  const h = pad2(d.getHours());
  const m = pad2(d.getMinutes());
  const s = pad2(d.getSeconds());
  switch (format) {
    case "%Y-%m-%d %H:%M":
      return `${Y}-${M}-${D} ${h}:${m}`;
    case "%Y-%m-%d %H:%M:%S":
      return `${Y}-${M}-${D} ${h}:${m}:${s}`;
    case "%m-%d %H:%M":
      return `${M}-${D} ${h}:${m}`;
    case "%H:%M:%S":
      return `${h}:${m}:${s}`;
    case "%H:%M":
      return `${h}:${m}`;
    case "%m-%d":
      return `${M}-${D}`;
  }
}

export function buildQuotaTimeLabels(start: number, end: number): string[] {
  const span = Math.max(1, end - start);
  let format: LocalDateTimeFormat;
  let divisions: number;
  if (span <= 599) {
    format = "%H:%M:%S";
    divisions = 8;
  } else if (span <= 86_399) {
    format = "%H:%M";
    divisions = 8;
  } else if (span <= 259_199) {
    format = "%m-%d %H:%M";
    divisions = 8;
  } else {
    format = "%m-%d";
    divisions = Math.max(1, Math.min(8, Math.trunc(span / 86_400)));
  }
  const labels: string[] = [];
  for (let i = 0; i <= divisions; i += 1) {
    const at = start + Math.trunc((span * i) / divisions);
    labels.push(formatLocalDateTime(at, format));
  }
  return labels;
}

export function parseCustomQuotaRange(
  from: string,
  until: string,
): { start: number; end: number } | null {
  const parseBound = (raw: string, isEnd: boolean): number | null => {
    const text = raw.trim();
    const dateOnly = /^(\d{4})-(\d{2})-(\d{2})$/.exec(text);
    if (dateOnly) {
      const y = Number(dateOnly[1]);
      const mo = Number(dateOnly[2]);
      const day = Number(dateOnly[3]);
      const d = isEnd
        ? new Date(y, mo - 1, day, 23, 59, 59, 0)
        : new Date(y, mo - 1, day, 0, 0, 0, 0);
      if (d.getFullYear() !== y || d.getMonth() !== mo - 1 || d.getDate() !== day) return null;
      return Math.floor(d.getTime() / 1_000);
    }
    const dateTime = /^(\d{4})-(\d{2})-(\d{2})[ T](\d{2}):(\d{2})$/.exec(text);
    if (dateTime) {
      const y = Number(dateTime[1]);
      const mo = Number(dateTime[2]);
      const day = Number(dateTime[3]);
      const hh = Number(dateTime[4]);
      const mm = Number(dateTime[5]);
      if (hh > 23 || mm > 59) return null;
      const d = new Date(y, mo - 1, day, hh, mm, isEnd ? 59 : 0, 0);
      if (d.getFullYear() !== y || d.getMonth() !== mo - 1 || d.getDate() !== day) return null;
      return Math.floor(d.getTime() / 1_000);
    }
    return null;
  };
  const start = parseBound(from, false);
  const end = parseBound(until, true);
  if (start === null || end === null || start >= end) return null;
  return { start, end };
}

const WEEKDAYS_EN = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"] as const;

export function formatResetLabel(
  resetsAt: number,
  nowSeconds: number,
  t: QuotaTranslator,
  eastAsian = false,
): string {
  const delta = resetsAt - nowSeconds;
  if (delta <= 0) {
    return t("usage.resets_soon");
  }
  const minutes = Math.floor((delta + 59) / 60);
  if (minutes < 60) {
    return t("usage.resets_in_minutes", { count: minutes });
  }
  if (minutes < 24 * 60) {
    const hours = Math.floor(minutes / 60);
    const remainder = minutes % 60;
    return remainder === 0
      ? t("usage.resets_in_hours", { count: hours })
      : t("usage.resets_in_hours_minutes", { hours, minutes: remainder });
  }
  const d = new Date(resetsAt * 1_000);
  if (Number.isNaN(d.getTime())) return t("usage.resets_soon");
  if (eastAsian) {
    return t("usage.resets_date", {
      date: `${d.getMonth() + 1}月${d.getDate()}日 ${pad2(d.getHours())}:${pad2(d.getMinutes())}`,
    });
  }
  const weekday = WEEKDAYS_EN[d.getDay()];
  const rawHour = d.getHours();
  const hour12 = rawHour % 12 === 0 ? 12 : rawHour % 12;
  const ampm = rawHour >= 12 ? "PM" : "AM";
  return t("usage.resets_date", {
    date: `${weekday} ${hour12}:${pad2(d.getMinutes())} ${ampm}`,
  });
}

export function orderedQuotaTabs(
  enabledProviders: readonly ProviderKind[],
  hasObservations: ReadonlyMap<ProviderKind, boolean>,
): ProviderKind[] {
  const withData: ProviderKind[] = [];
  const withoutData: ProviderKind[] = [];
  for (const p of enabledProviders) {
    if (hasObservations.get(p) === true) {
      withData.push(p);
    } else {
      withoutData.push(p);
    }
  }
  return [...withData, ...withoutData];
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
      points.push({ at: sample.at, value, gap, slope: 0 });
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

  // Cache shape-preserving monotone tangents per uninterrupted run, matching
  // desktop `src/app/quota/model.rs::prepare_history`.
  for (const lane of series) {
    const axis = axes[lane.axis]!;
    let runStart = 0;
    while (runStart < lane.points.length) {
      let runEnd = runStart + 1;
      while (runEnd < lane.points.length && !lane.points[runEnd]!.gap) {
        runEnd += 1;
      }
      const runLen = runEnd - runStart;
      if (runLen >= 3) {
        const originAt = lane.points[runStart]!.at;
        const pts: Array<readonly [number, number]> = [];
        for (let i = runStart; i < runEnd; i += 1) {
          const pt = lane.points[i]!;
          pts.push([pt.at - originAt, quotaAxisHeightFraction(axis, pt.value)]);
        }
        const tangents = monotoneTangents(pts);
        for (let i = 0; i < runLen; i += 1) {
          lane.points[runStart + i]!.slope = tangents[i]!;
        }
      }
      runStart = runEnd;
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
