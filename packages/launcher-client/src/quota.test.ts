import { describe, expect, test } from "bun:test";
import {
  displayPlanBalanceLabel,
  displayPlanBalanceUnit,
  displayPlanWindowLabel,
  hasPlanQuota,
  mergeLivePlanUsage,
  prepareQuotaView,
  type QuotaTranslator,
} from "./quota";
import type { PlanUsage, QuotaSample } from "./generated";

const zhT: QuotaTranslator = (key, params) => {
  const dict: Record<string, string> = {
    "usage.hour_limit": "%{count} 小时额度",
    "usage.weekly_limit": "每周额度",
    "usage.limit_suffix": "额度",
    "usage.scoped_limit": "%{period} · %{name}",
    "usage.weekly_all_models": "每周（所有模型）",
    "usage.weekly_model": "每周（%{model}）",
    "quota.extra_usage": "额外用量",
    "quota.credit_balance": "积分余额",
    "quota.credit_unit": "积分",
    "quota.cloud_credits": "云端额度",
  };
  let text = dict[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      text = text.replaceAll(`%{${k}}`, String(v));
    }
  }
  return text;
};

describe("quota presentation helpers", () => {
  test("localizes structured PlanWindowLabel and PlanBalance on the client", () => {
    expect(
      displayPlanWindowLabel(
        {
          id: "primary_window:300",
          label: "5-hour limit",
          labelKind: {
            kind: "period",
            period: { kind: "hours", count: 5 },
          },
          percent: 20,
          resetsAt: null,
        },
        zhT,
      ),
    ).toBe("5 小时额度");

    expect(
      displayPlanWindowLabel(
        {
          id: "secondary_window:10080:Code review",
          label: "Weekly · Code review",
          labelKind: {
            kind: "period",
            period: { kind: "weekly" },
            scope: "Code review",
            prefix: "openai-codex",
          },
          percent: 10,
          resetsAt: null,
        },
        zhT,
      ),
    ).toBe("openai-codex · 每周 · Code review");

    const balance = { label: "Credit balance", currency: "credits", remaining: 12.5 };
    expect(displayPlanBalanceLabel(balance, zhT)).toBe("积分余额");
    expect(displayPlanBalanceUnit(balance, zhT)).toBe("积分");
  });

  test("mergeLivePlanUsage retains bankedResets and non-overlapping windows", () => {
    const previous: PlanUsage = {
      planLabel: "Pro",
      windows: [
        { id: "primary_window:300", label: "5-hour limit", percent: 10, resetsAt: null },
        { id: "secondary_window:10080:Code review", label: "Weekly · Code review", percent: 30, resetsAt: null },
      ],
      balances: [{ label: "Credit balance", currency: "credits", remaining: 15 }],
      bankedResets: [{ source: "Codex", count: 2, usableNow: 1, grants: [] }],
    };
    const merged = mergeLivePlanUsage(previous, {
      planLabel: "Pro",
      windows: [
        { id: "primary_window:300", label: "5-hour limit", percent: 45, resetsAt: 999 },
      ],
      balances: [],
      bankedResets: [],
    });
    expect(merged.windows).toHaveLength(2);
    expect(merged.windows[0]!.percent).toBe(45);
    expect(merged.windows[1]!.id).toBe("secondary_window:10080:Code review");
    expect(merged.balances).toEqual(previous.balances);
    expect(merged.bankedResets).toEqual(previous.bankedResets);
    expect(hasPlanQuota(merged)).toBe(true);
  });

  test("prepareQuotaView surfaces retained anchor when range is empty and detects gaps", () => {
    const samples: QuotaSample[] = [
      {
        at: 100,
        usage: {
          planLabel: "Go",
          windows: [{ id: "weekly", label: "Weekly", percent: 25, resetsAt: null }],
          balances: [],
          bankedResets: [],
        },
      },
    ];
    const emptyRangeView = prepareQuotaView(samples, 500, 1000, 300, zhT);
    expect(emptyRangeView.observations).toHaveLength(0);
    expect(emptyRangeView.anchor?.at).toBe(100);
    expect(emptyRangeView.anchor?.usage.windows[0]!.percent).toBe(25);

    const activeView = prepareQuotaView(
      [
        {
          at: 500,
          usage: {
            planLabel: null,
            windows: [{ id: "w", label: "W", percent: 10, resetsAt: null }],
            balances: [],
            bankedResets: [],
          },
        },
        { at: 600, usage: null },
        {
          at: 700,
          usage: {
            planLabel: null,
            windows: [{ id: "w", label: "W", percent: 40, resetsAt: null }],
            balances: [],
            bankedResets: [],
          },
        },
      ],
      500,
      1000,
      300,
      zhT,
    );
    expect(activeView.series[0]!.points[1]!.gap).toBe(true);
    expect(activeView.series[0]!.points[1]!.value).toBe(60);
  });
});
