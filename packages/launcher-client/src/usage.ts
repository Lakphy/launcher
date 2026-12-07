import type {
  ProviderDay,
  ProviderKind,
  UsageProvider,
  UsageWindow,
} from "./generated";
import { monotoneTangents } from "./quota";

export const USAGE_PROVIDERS: readonly UsageProvider[] = [
  "claude",
  "codex",
  "antigravity",
];

export function usageProviderLabel(provider: UsageProvider): string {
  switch (provider) {
    case "claude":
      return "Claude Code";
    case "codex":
      return "Codex";
    case "antigravity":
      return "Antigravity";
  }
}

export function usageProviderKind(provider: UsageProvider): ProviderKind {
  return provider;
}

export function usageProviderForKind(kind: ProviderKind): UsageProvider | null {
  switch (kind) {
    case "claude":
      return "claude";
    case "codex":
      return "codex";
    case "antigravity":
      return "antigravity";
    default:
      return null;
  }
}

export function usageProviderIndex(provider: UsageProvider): number {
  switch (provider) {
    case "claude":
      return 0;
    case "codex":
      return 1;
    case "antigravity":
      return 2;
  }
}

export function providerDay(
  byProvider: readonly ProviderDay[] | undefined,
  provider: UsageProvider,
): ProviderDay {
  return byProvider?.[usageProviderIndex(provider)] ?? { costUsd: 0, totalTokens: 0 };
}

/* Provider capability matrix — mirrors crates/launcher-protocol/src/model.rs */

export function providerCommand(provider: ProviderKind): string {
  switch (provider) {
    case "amp":
      return "amp";
    case "antigravity":
      return "agy";
    case "claude":
      return "claude";
    case "codex":
      return "codex";
    case "cursor":
      return "cursor-agent";
    case "deepSeek":
      return "dsh";
    case "fx":
      return "fx";
    case "openCode":
      return "opencode";
    case "grok":
      return "grok";
    case "kimi":
      return "kimi";
    case "ohMyPi":
      return "omp";
    case "pi":
      return "pi";
  }
}

export function supportsConversationRollback(provider: ProviderKind): boolean {
  return provider !== "kimi" && provider !== "fx";
}

export function supportsConversationFork(provider: ProviderKind): boolean {
  return provider !== "kimi" && provider !== "fx";
}

export function supportsModelDiscovery(provider: ProviderKind): boolean {
  return provider !== "amp";
}

export function supportsUsageHistory(provider: ProviderKind): boolean {
  return provider === "claude" || provider === "codex" || provider === "antigravity";
}

export function supportsMcp(provider: ProviderKind): boolean {
  return provider !== "deepSeek" && provider !== "fx";
}

export function supportsComputerUse(provider: ProviderKind): boolean {
  return (
    provider === "codex" ||
    provider === "openCode" ||
    provider === "grok" ||
    provider === "pi"
  );
}

export function commandsAreSessionScoped(provider: ProviderKind): boolean {
  return (
    provider === "antigravity" ||
    provider === "cursor" ||
    provider === "deepSeek" ||
    provider === "fx" ||
    provider === "grok" ||
    provider === "kimi"
  );
}

/* Date helpers (UTC calendar math on YYYY-MM-DD strings) */

function parseIsoDay(iso: string): { y: number; m: number; d: number } | null {
  const match = /^(\d{4})-(\d{2})-(\d{2})$/.exec(iso);
  if (!match) return null;
  return { y: Number(match[1]), m: Number(match[2]), d: Number(match[3]) };
}

function formatIsoDayUtc(date: Date): string {
  const y = date.getUTCFullYear();
  const m = String(date.getUTCMonth() + 1).padStart(2, "0");
  const d = String(date.getUTCDate()).padStart(2, "0");
  return `${y}-${m}-${d}`;
}

export function enumerateDays(sinceDay: string, untilDay: string): string[] {
  const s = parseIsoDay(sinceDay);
  const u = parseIsoDay(untilDay);
  if (!s || !u) return [];
  const startMs = Date.UTC(s.y, s.m - 1, s.d);
  const endMs = Date.UTC(u.y, u.m - 1, u.d);
  if (startMs > endMs) return [];
  const days: string[] = [];
  const cursor = new Date(startMs);
  while (cursor.getTime() <= endMs && days.length < 4000) {
    days.push(formatIsoDayUtc(cursor));
    cursor.setUTCDate(cursor.getUTCDate() + 1);
  }
  return days;
}

export function firstOfMonth(day: string): string {
  const parsed = parseIsoDay(day);
  if (!parsed) return day;
  return `${String(parsed.y).padStart(4, "0")}-${String(parsed.m).padStart(2, "0")}-01`;
}

export function daysInMonth(firstDay: string): number {
  const parsed = parseIsoDay(firstDay);
  if (!parsed) return 30;
  return new Date(Date.UTC(parsed.y, parsed.m, 0)).getUTCDate();
}

export function enumerateMonths(earliest: string, untilDay: string): string[] {
  const s = parseIsoDay(earliest);
  const u = parseIsoDay(untilDay);
  if (!s || !u) return [];
  const months: string[] = [];
  let y = s.y;
  let m = s.m;
  while (y < u.y || (y === u.y && m <= u.m)) {
    months.push(`${String(y).padStart(4, "0")}-${String(m).padStart(2, "0")}-01`);
    m += 1;
    if (m > 12) {
      m = 1;
      y += 1;
    }
    if (months.length >= 240) break;
  }
  return months;
}

export function usageWindowBounds(window: UsageWindow, today = new Date()): [string, string] {
  const y = today.getFullYear();
  const m = today.getMonth();
  const d = today.getDate();
  const end = new Date(Date.UTC(y, m, d));
  if (window === "thisMonth") {
    return [formatIsoDayUtc(new Date(Date.UTC(y, m, 1))), formatIsoDayUtc(end)];
  }
  if (window === "lastMonth") {
    const start = new Date(Date.UTC(y, m - 1, 1));
    const last = new Date(Date.UTC(y, m, 0));
    return [formatIsoDayUtc(start), formatIsoDayUtc(last)];
  }
  if ("trailingDays" in window) {
    const n = Math.max(1, window.trailingDays);
    const start = new Date(Date.UTC(y, m, d - (n - 1)));
    return [formatIsoDayUtc(start), formatIsoDayUtc(end)];
  }
  const months = Math.max(1, window.months);
  const start = new Date(Date.UTC(y, m - (months - 1), 1));
  return [formatIsoDayUtc(start), formatIsoDayUtc(end)];
}

/* Chart math */

export interface CurveSegment {
  from: [number, number];
  c1: [number, number];
  c2: [number, number];
  to: [number, number];
}

export function smoothCurve(
  points: ReadonlyArray<readonly [number, number]>,
): CurveSegment[] {
  if (points.length < 2) return [];
  const tangents = monotoneTangents(points);
  const segments: CurveSegment[] = [];
  for (let i = 0; i < points.length - 1; i += 1) {
    const from = points[i]!;
    const to = points[i + 1]!;
    const dx = to[0] - from[0];
    segments.push({
      from: [from[0], from[1]],
      c1: [from[0] + dx / 3, from[1] + (tangents[i]! * dx) / 3],
      c2: [to[0] - dx / 3, to[1] - (tangents[i + 1]! * dx) / 3],
      to: [to[0], to[1]],
    });
  }
  return segments;
}

export function niceScale(peak: number, count: number): { max: number; ticks: number[] } {
  if (peak <= 0 || !Number.isFinite(peak)) {
    return { max: 0, ticks: [0] };
  }
  const rawStep = peak / Math.max(1, count);
  const magnitude = 10 ** Math.floor(Math.log10(rawStep));
  const normalized = rawStep / magnitude;
  const stepFactor =
    normalized > 5 ? 10 : normalized > 2 ? 5 : normalized > 1 ? 2 : 1;
  const step = stepFactor * magnitude;
  const max = Math.ceil(peak / step) * step;
  const ticks: number[] = [];
  let value = 0;
  while (value <= max + step * 1e-6 && ticks.length < 20) {
    ticks.push(value);
    value += step;
  }
  return { max, ticks };
}

/* Formatting — matches src/app/usage_page.rs exactly */

function groupThousands(numStr: string): string {
  const dot = numStr.indexOf(".");
  const integer = dot === -1 ? numStr : numStr.slice(0, dot);
  const fraction = dot === -1 ? null : numStr.slice(dot + 1);
  const grouped = integer.replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  return fraction === null ? grouped : `${grouped}.${fraction}`;
}

export function formatUsd(value: number): string {
  const clamped = Number.isFinite(value) ? Math.max(0, value) : 0;
  return `$${groupThousands(clamped.toFixed(2))}`;
}

export function formatCount(value: number): string {
  const clamped = Number.isFinite(value) ? Math.max(0, Math.round(value)) : 0;
  return groupThousands(String(clamped));
}

export function formatTokensCompact(value: number): string {
  if (!Number.isFinite(value)) return "0";
  const abs = Math.abs(value);
  let scaled: number;
  let suffix: string;
  if (abs >= 1e12) {
    scaled = value / 1e12;
    suffix = "T";
  } else if (abs >= 1e9) {
    scaled = value / 1e9;
    suffix = "B";
  } else if (abs >= 1e6) {
    scaled = value / 1e6;
    suffix = "M";
  } else if (abs >= 1e3) {
    scaled = value / 1e3;
    suffix = "K";
  } else {
    return formatCount(Math.max(0, Math.round(value)));
  }
  const digits = Math.abs(scaled) >= 100 ? 0 : Math.abs(scaled) >= 10 ? 1 : 2;
  let text = scaled.toFixed(digits);
  const dot = text.indexOf(".");
  if (dot !== -1 && /^0+$/.test(text.slice(dot + 1))) {
    text = text.slice(0, dot);
  }
  return `${text}${suffix}`;
}

export function formatPercent(share: number): string {
  const clamped = Number.isFinite(share) ? share : 0;
  return `${(clamped * 100).toFixed(1)}%`;
}

const SHORT_MONTHS_EN = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
] as const;

const LONG_MONTHS_EN = [
  "January",
  "February",
  "March",
  "April",
  "May",
  "June",
  "July",
  "August",
  "September",
  "October",
  "November",
  "December",
] as const;

export function formatDayShort(day: string, eastAsian = false): string {
  const p = parseIsoDay(day);
  if (!p) return day;
  if (eastAsian) return `${p.m}月${p.d}日`;
  return `${SHORT_MONTHS_EN[p.m - 1] ?? p.m} ${p.d}`;
}

export function formatMonth(firstDay: string, eastAsian = false): string {
  const p = parseIsoDay(firstDay);
  if (!p) return firstDay;
  if (eastAsian) return `${p.y}年${p.m}月`;
  return `${LONG_MONTHS_EN[p.m - 1] ?? p.m} ${p.y}`;
}

export function formatMonthShort(day: string, eastAsian = false): string {
  const p = parseIsoDay(day);
  if (!p) return day;
  if (eastAsian) return `${p.y}年${p.m}月`;
  return `${SHORT_MONTHS_EN[p.m - 1] ?? p.m} ${p.y}`;
}

export function usageTopModelsLabel(
  topModels: ReadonlyArray<readonly [string, number]>,
): string | null {
  if (!topModels.length) return null;
  const base = topModels
    .slice(0, 2)
    .map(([name]) => name)
    .join(" · ");
  return topModels.length > 2 ? `${base} · +${topModels.length - 2}` : base;
}
