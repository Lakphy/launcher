import { describe, expect, test } from "bun:test";
import {
  buildQuotaTimeLabels,
  formatQuotaAxisTick,
  monotoneTangents,
  orderedQuotaTabs,
  parseCustomQuotaRange,
} from "./quota";
import {
  enumerateDays,
  enumerateMonths,
  formatDayShort,
  formatMonth,
  formatTokensCompact,
  formatUsd,
  niceScale,
  smoothCurve,
  usageTopModelsLabel,
} from "./usage";

describe("usage & quota presentation parity helpers", () => {
  test("formatUsd groups thousands and keeps two decimals", () => {
    expect(formatUsd(0)).toBe("$0.00");
    expect(formatUsd(1234.5)).toBe("$1,234.50");
    expect(formatUsd(1234567.891)).toBe("$1,234,567.89");
  });

  test("formatTokensCompact matches desktop three significant figures", () => {
    expect(formatTokensCompact(804_000)).toBe("804K");
    expect(formatTokensCompact(76_700_000)).toBe("76.7M");
    expect(formatTokensCompact(19_900_000_000)).toBe("19.9B");
    expect(formatTokensCompact(950)).toBe("950");
    expect(formatTokensCompact(1_000)).toBe("1K");
    expect(formatTokensCompact(1_500)).toBe("1.50K");
  });

  test("niceScale rounds up to readable 1/2/5 steps", () => {
    expect(niceScale(97, 4)).toEqual({ max: 100, ticks: [0, 50, 100] });
    expect(niceScale(0, 4)).toEqual({ max: 0, ticks: [0] });
    expect(niceScale(0.37, 4).max).toBeGreaterThanOrEqual(0.37);
  });

  test("monotoneTangents & smoothCurve never overshoot flat runs", () => {
    const pts: Array<readonly [number, number]> = [
      [0, 100],
      [10, 100],
      [20, 0],
      [30, 100],
      [40, 100],
    ];
    const tangents = monotoneTangents(pts);
    expect(tangents[0]).toBe(0);
    expect(tangents[1]).toBe(0);
    expect(tangents[3]).toBe(0);
    expect(tangents[4]).toBe(0);
    const segs = smoothCurve(pts);
    expect(segs).toHaveLength(4);
    for (const seg of segs) {
      expect(seg.c1[1]).toBeGreaterThanOrEqual(-0.001);
      expect(seg.c1[1]).toBeLessThanOrEqual(100.001);
      expect(seg.c2[1]).toBeGreaterThanOrEqual(-0.001);
      expect(seg.c2[1]).toBeLessThanOrEqual(100.001);
    }
  });

  test("enumerateDays & enumerateMonths include gap calendar dates", () => {
    expect(enumerateDays("2026-02-27", "2026-03-02")).toEqual([
      "2026-02-27",
      "2026-02-28",
      "2026-03-01",
      "2026-03-02",
    ]);
    expect(enumerateMonths("2025-11-01", "2026-02-15")).toEqual([
      "2025-11-01",
      "2025-12-01",
      "2026-01-01",
      "2026-02-01",
    ]);
  });

  test("formatDayShort & formatMonth support East Asian locales", () => {
    expect(formatDayShort("2026-08-07", false)).toBe("Aug 7");
    expect(formatDayShort("2026-08-07", true)).toBe("8月7日");
    expect(formatMonth("2026-08-01", false)).toBe("August 2026");
    expect(formatMonth("2026-08-01", true)).toBe("2026年8月");
  });

  test("usageTopModelsLabel summarizes hidden count", () => {
    expect(usageTopModelsLabel([])).toBeNull();
    expect(
      usageTopModelsLabel([
        ["gpt-5", 30],
        ["claude-4", 20],
        ["gemini", 10],
      ]),
    ).toBe("gpt-5 · claude-4 · +1");
  });

  test("quota axis ticks, time labels, custom range & tab ordering match desktop", () => {
    expect(formatQuotaAxisTick({ currency: null, min: 0, max: 100 }, 3)).toBe("75%");
    expect(formatQuotaAxisTick({ currency: "USD", min: 0, max: 20 }, 2)).toBe("10.0");
    expect(buildQuotaTimeLabels(0, 7 * 86_400)).toHaveLength(8);
    expect(parseCustomQuotaRange("2026-08-01", "2026-08-02")).not.toBeNull();
    expect(parseCustomQuotaRange("2026-08-02", "2026-08-01")).toBeNull();
    expect(
      orderedQuotaTabs(
        ["amp", "claude", "codex", "grok"],
        new Map([
          ["codex", true],
          ["grok", true],
          ["claude", false],
        ]),
      ),
    ).toEqual(["codex", "grok", "amp", "claude"]);
  });
});
