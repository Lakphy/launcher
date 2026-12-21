import { BottomSheetScrollView } from "@expo/ui/community/bottom-sheet";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  displayPlanBalanceLabel,
  displayPlanWindowLabel,
  formatPlanBalanceValue,
  hasPlanQuota,
  prepareQuotaView,
  quotaPollIntervalSeconds,
  type PlanUsage,
  type ProviderKind,
  type QuotaTranslator,
} from "@launcher/client";
import { useMemo, useState } from "react";
import {
  ActivityIndicator,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  View,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { AppSymbol } from "@/components/app-symbol";
import { Radius } from "@/constants/theme";
import { useTheme } from "@/hooks/use-theme";
import {
  daemonKeys,
  fetchPlanUsage,
  loadDaemonSettings,
  loadQuotaHistory,
  probeProvider,
} from "@/lib/daemon-api";
import { useDaemon } from "@/lib/daemon-context";

const ALL_PROVIDERS: Array<{ kind: ProviderKind; label: string }> = [
  { kind: "amp", label: "Amp" },
  { kind: "antigravity", label: "Antigravity" },
  { kind: "claude", label: "Claude" },
  { kind: "codex", label: "Codex" },
  { kind: "cursor", label: "Cursor" },
  { kind: "deepSeek", label: "DeepSeek" },
  { kind: "fx", label: "Fx" },
  { kind: "grok", label: "Grok" },
  { kind: "kimi", label: "Kimi" },
  { kind: "ohMyPi", label: "OMP" },
  { kind: "openCode", label: "OpenCode" },
  { kind: "pi", label: "Pi" },
];

const mobileTranslator: QuotaTranslator = (key, params) => {
  const dict: Record<string, string> = {
    "usage.hour_limit": "%{count}-hour limit",
    "usage.day_limit": "%{count}-day limit",
    "usage.daily_limit": "Daily limit",
    "usage.weekly_limit": "Weekly limit",
    "usage.monthly_limit": "Monthly limit",
    "usage.usage_limit": "Usage limit",
    "usage.limit_suffix": " limit",
    "usage.scoped_limit": "%{period} · %{name}",
    "usage.weekly_all_models": "Weekly · all models",
    "usage.weekly_model": "Weekly · %{model}",
    "quota.monthly_code": "Monthly coding limit",
    "quota.extra_usage": "Extra usage",
    "quota.credit_balance": "Credit balance",
    "quota.credit_unit": "credits",
    "quota.cloud_credits": "Cloud credits",
    "quota.granted_balance": "Granted balance",
    "quota.topped_up_balance": "Topped-up balance",
  };
  let text = dict[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      text = text.replaceAll(`%{${k}}`, String(v));
    }
  }
  return text;
};

function formatStamp(atSeconds: number): string {
  const date = new Date(atSeconds * 1000);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function formatReset(resetsAt: number, nowSeconds: number): string {
  const delta = resetsAt - nowSeconds;
  if (delta <= 0) return "Resets soon";
  const mins = Math.ceil(delta / 60);
  if (mins < 60) return `Resets in ${mins}m`;
  if (mins < 24 * 60) {
    const hours = Math.floor(mins / 60);
    const rem = mins % 60;
    return rem === 0 ? `Resets in ${hours}h` : `Resets in ${hours}h ${rem}m`;
  }
  return `Resets ${formatStamp(resetsAt)}`;
}

export function QuotaSurface({
  initialProvider,
  header,
}: {
  initialProvider: ProviderKind;
  header: (action: React.ReactNode, subtitle?: string) => React.ReactNode;
}) {
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const queryClient = useQueryClient();
  const { activeProfile, client, phase } = useDaemon();
  const profileId = activeProfile?.id ?? "disconnected";
  const [manualProvider, setManualProvider] = useState<ProviderKind>(initialProvider);
  const [refreshing, setRefreshing] = useState(false);
  const [nowSeconds, setNowSeconds] = useState(() => Math.floor(Date.now() / 1000));

  const settingsQuery = useQuery({
    queryKey: daemonKeys.settings(profileId),
    queryFn: () => loadDaemonSettings(client!),
    enabled: Boolean(client && phase === "connected"),
    staleTime: 30_000,
  });

  const disabledSet = useMemo(
    () => new Set(settingsQuery.data?.disabled_providers ?? []),
    [settingsQuery.data?.disabled_providers],
  );

  const selectedProvider = useMemo<ProviderKind>(() => {
    if (!disabledSet.has(manualProvider)) return manualProvider;
    return (
      ALL_PROVIDERS.find((item) => !disabledSet.has(item.kind))?.kind ??
      manualProvider
    );
  }, [disabledSet, manualProvider]);

  const binary = settingsQuery.data?.provider_binary_overrides?.[selectedProvider] ?? null;
  const probe = useQuery({
    queryKey: [...daemonKeys.provider(profileId, selectedProvider), binary],
    queryFn: () => probeProvider(client!, selectedProvider, settingsQuery.data!, {
      discoverModels: false,
      probeVersion: false,
    }),
    enabled: Boolean(client && phase === "connected" && settingsQuery.data && !disabledSet.has(selectedProvider)),
    staleTime: 60_000,
  });
  const instance = probe.data?.instance_id;
  const usageKey = [...daemonKeys.planUsage(profileId, selectedProvider), instance ?? null];

  const historyQuery = useQuery({
    queryKey: [...daemonKeys.quotaHistory(profileId, selectedProvider), instance ?? null],
    queryFn: () => loadQuotaHistory(client!, selectedProvider),
    enabled: Boolean(client && phase === "connected" && !probe.isPending),
  });

  const liveQuery = useQuery({
    queryKey: usageKey,
    queryFn: () => fetchPlanUsage(client!, selectedProvider, settingsQuery.data, null, false),
    enabled: Boolean(client && phase === "connected" && !probe.isPending && !disabledSet.has(selectedProvider)),
    staleTime: 30_000,
  });

  const providersWithData = useMemo(
    () => new Set(historyQuery.data?.providersWithData ?? []),
    [historyQuery.data?.providersWithData],
  );

  const visibleProviders = useMemo(() => {
    const enabled = ALL_PROVIDERS.filter((item) => !disabledSet.has(item.kind));
    return [
      ...enabled.filter((item) => providersWithData.has(item.kind) || item.kind === initialProvider),
      ...enabled.filter((item) => !providersWithData.has(item.kind) && item.kind !== initialProvider),
    ];
  }, [disabledSet, initialProvider, providersWithData]);

  const effectiveNowSeconds = Math.max(
    nowSeconds,
    Math.floor(Math.max(historyQuery.dataUpdatedAt, liveQuery.dataUpdatedAt) / 1000),
  );
  const prepared = useMemo(() => {
    if (!historyQuery.data) return null;
    return prepareQuotaView(
      historyQuery.data.samples,
      effectiveNowSeconds - 7 * 86400,
      effectiveNowSeconds,
      quotaPollIntervalSeconds(selectedProvider),
      mobileTranslator,
    );
  }, [effectiveNowSeconds, historyQuery.data, selectedProvider]);

  const latestPersisted: { at: number; usage: PlanUsage } | null = useMemo(() => {
    if (!historyQuery.data) return null;
    for (let i = historyQuery.data.samples.length - 1; i >= 0; i -= 1) {
      const sample = historyQuery.data.samples[i]!;
      if (sample.usage && hasPlanQuota(sample.usage)) {
        return { at: sample.at, usage: sample.usage };
      }
    }
    return null;
  }, [historyQuery.data]);

  const activePlan =
    (liveQuery.data && hasPlanQuota(liveQuery.data) ? liveQuery.data : null) ??
    latestPersisted?.usage ??
    prepared?.anchor?.usage ??
    null;
  const activeMeasuredAt = liveQuery.data && hasPlanQuota(liveQuery.data)
    ? effectiveNowSeconds
    : latestPersisted?.at ?? prepared?.anchor?.at ?? null;

  const handleRefresh = async () => {
    if (!client || phase !== "connected" || refreshing) return;
    setRefreshing(true);
    try {
      const current = await probe.refetch();
      const usage = await fetchPlanUsage(client, selectedProvider, settingsQuery.data, null, true);
      queryClient.setQueryData(
        [...daemonKeys.planUsage(profileId, selectedProvider), current.data?.instance_id ?? null], usage,
      );
      setNowSeconds(Math.floor(Date.now() / 1000));
      await queryClient.invalidateQueries({
        queryKey: daemonKeys.quotaHistoryRoot(profileId),
      });
    } finally {
      setRefreshing(false);
    }
  };

  const refreshButton = (
    <Pressable
      accessibilityLabel="Refresh quota"
      disabled={refreshing}
      hitSlop={8}
      style={({ pressed }) => [
        styles.refreshButton,
        {
          backgroundColor: theme.overlay,
          opacity: pressed || refreshing ? 0.6 : 1,
        },
      ]}
      onPress={() => void handleRefresh()}
    >
      {refreshing ? (
        <ActivityIndicator color={theme.textSecondary} size="small" />
      ) : (
        <AppSymbol
          name={{ ios: "arrow.clockwise", android: "refresh", web: "refresh" }}
          size={15}
          tintColor={theme.textSecondary}
        />
      )}
    </Pressable>
  );

  const errorMessage =
    (liveQuery.error instanceof Error ? liveQuery.error.message : null) ??
    (historyQuery.error instanceof Error ? historyQuery.error.message : null);

  return (
    <View style={styles.root}>
      {header(refreshButton, activePlan?.planLabel ?? "Daemon-tracked account limits")}
      {instance ? (
        <Text style={{ color: theme.text, paddingHorizontal: 16, fontSize: 13 }}>
          Instance {instance.slice(0, 8)} · {liveQuery.isSuccess && liveQuery.data ? "Account verified by quota check" : "Sign-in unverified"}
        </Text>
      ) : null}
      <ScrollView
        contentContainerStyle={styles.tabRow}
        horizontal
        showsHorizontalScrollIndicator={false}
        style={[styles.tabsWrap, { borderBottomColor: theme.border }]}
      >
        {visibleProviders.map((item) => {
          const active = item.kind === selectedProvider;
          const hasData = providersWithData.has(item.kind);
          return (
            <Pressable
              key={item.kind}
              style={[
                styles.tabChip,
                {
                  backgroundColor: active ? theme.overlayStrong : theme.overlay,
                  borderColor: active ? theme.borderStrong : "transparent",
                },
              ]}
              onPress={() => setManualProvider(item.kind)}
            >
              <Text
                style={[
                  styles.tabText,
                  {
                    color: active
                      ? theme.text
                      : hasData
                        ? theme.textSecondary
                        : theme.textTertiary,
                  },
                ]}
              >
                {item.label}
              </Text>
            </Pressable>
          );
        })}
      </ScrollView>

      <BottomSheetScrollView
        contentContainerStyle={[
          styles.content,
          { paddingBottom: Math.max(24, insets.bottom + 16) },
        ]}
      >
        {errorMessage ? (
          <View style={[styles.card, { borderColor: theme.warning }]}>
            <Text style={[styles.errorText, { color: theme.warning }]}>
              {errorMessage}
            </Text>
          </View>
        ) : null}

        {liveQuery.isPending && historyQuery.isPending ? (
          <View style={styles.loadingBox}>
            <ActivityIndicator color={theme.textTertiary} />
            <Text style={[styles.muted, { color: theme.textTertiary }]}>
              Loading quota…
            </Text>
          </View>
        ) : activePlan ? (
          <View style={styles.stack}>
            {activeMeasuredAt != null ? (
              <Text style={[styles.measured, { color: theme.textTertiary }]}>
                Measured {formatStamp(activeMeasuredAt)}
                {prepared?.observations.length
                  ? ` · ${prepared.observations.length} samples in 7d`
                  : ""}
              </Text>
            ) : null}

            {(activePlan.balances ?? []).length > 0 ? (
              <View style={[styles.card, { backgroundColor: theme.overlay, borderColor: theme.border }]}>
                {(activePlan.balances ?? []).map((balance) => (
                  <View
                    key={`${balance.currency}:${balance.label}`}
                    style={styles.balanceRow}
                  >
                    <Text style={[styles.rowLabel, { color: theme.text }]}>
                      {displayPlanBalanceLabel(balance, mobileTranslator)}
                    </Text>
                    <Text style={[styles.rowValue, { color: theme.text }]}>
                      {formatPlanBalanceValue(balance, mobileTranslator)}
                    </Text>
                  </View>
                ))}
              </View>
            ) : null}

            {activePlan.windows.length > 0 ? (
              <View style={[styles.card, { backgroundColor: theme.overlay, borderColor: theme.border }]}>
                {activePlan.windows.map((lane) => {
                  const used = Math.max(0, Math.min(100, lane.percent));
                  const barColor =
                    used >= 95 ? theme.danger : used >= 80 ? theme.warning : theme.textSecondary;
                  return (
                    <View
                      key={lane.id || lane.label}
                      style={styles.windowBlock}
                    >
                      <View style={styles.windowHeader}>
                        <Text numberOfLines={1} style={[styles.rowLabel, { color: theme.text }]}>
                          {displayPlanWindowLabel(lane, mobileTranslator)}
                        </Text>
                        <Text style={[styles.rowValue, { color: theme.textSecondary }]}>
                          {used.toFixed(0)}% used
                        </Text>
                      </View>
                      <View style={[styles.barTrack, { backgroundColor: theme.overlayStrong }]}>
                        <View
                          style={[
                            styles.barFill,
                            { backgroundColor: barColor, width: `${Math.max(2, used)}%` },
                          ]}
                        />
                      </View>
                      {lane.resetsAt != null ? (
                        <Text style={[styles.resetText, { color: theme.textTertiary }]}>
                          {formatReset(lane.resetsAt, effectiveNowSeconds)}
                        </Text>
                      ) : null}
                    </View>
                  );
                })}
              </View>
            ) : null}

            {(activePlan.bankedResets ?? []).map((reset) => (
              <View
                key={`reset:${reset.source}`}
                style={[styles.card, { backgroundColor: theme.overlay, borderColor: theme.border }]}
              >
                <Text style={[styles.rowLabel, { color: theme.text }]}>
                  {reset.source} banked resets: {reset.count}
                  {reset.usableNow != null ? ` (usable now: ${reset.usableNow})` : ""}
                </Text>
                {(reset.grants ?? []).map((grant, idx) => (
                  <View key={idx} style={[styles.grantRow, { borderLeftColor: theme.borderStrong }]}>
                    <Text style={[styles.grantTitle, { color: theme.text }]}>
                      {grant.title || "Limit reset"}
                      {grant.count > 1 ? ` × ${grant.count}` : ""}
                    </Text>
                    {grant.description ? (
                      <Text style={[styles.muted, { color: theme.textSecondary }]}>
                        {grant.description}
                      </Text>
                    ) : null}
                    <Text style={[styles.resetText, { color: theme.textTertiary }]}>
                      {grant.expiresAt != null
                        ? `Expires ${formatStamp(grant.expiresAt)}`
                        : "Expiry unspecified"}
                    </Text>
                  </View>
                ))}
              </View>
            ))}
          </View>
        ) : (
          <View style={styles.loadingBox}>
            <Text style={[styles.muted, { color: theme.textSecondary }]}>
              No quota readings available for this provider yet.
            </Text>
          </View>
        )}
      </BottomSheetScrollView>
    </View>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  refreshButton: {
    alignItems: "center",
    borderRadius: Radius.small,
    height: 30,
    justifyContent: "center",
    width: 30,
  },
  tabsWrap: {
    borderBottomWidth: StyleSheet.hairlineWidth,
    flexGrow: 0,
  },
  tabRow: {
    alignItems: "center",
    flexDirection: "row",
    gap: 6,
    paddingHorizontal: 14,
    paddingVertical: 10,
  },
  tabChip: {
    borderRadius: Radius.pill,
    borderWidth: 1,
    paddingHorizontal: 12,
    paddingVertical: 6,
  },
  tabText: { fontSize: 12.5, fontWeight: "500" },
  content: { gap: 12, padding: 14 },
  stack: { gap: 12 },
  measured: { fontSize: 11.5 },
  card: {
    borderRadius: Radius.medium,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 12,
    padding: 13,
  },
  balanceRow: {
    alignItems: "center",
    flexDirection: "row",
    justifyContent: "space-between",
    gap: 12,
  },
  windowBlock: { gap: 6 },
  windowHeader: {
    alignItems: "center",
    flexDirection: "row",
    justifyContent: "space-between",
    gap: 8,
  },
  rowLabel: { flex: 1, fontSize: 13, fontWeight: "600" },
  rowValue: { fontSize: 12.5, fontVariant: ["tabular-nums"], fontWeight: "600" },
  barTrack: { borderRadius: Radius.pill, height: 5, overflow: "hidden" },
  barFill: { borderRadius: Radius.pill, height: 5 },
  resetText: { fontSize: 11 },
  grantRow: { borderLeftWidth: 2, gap: 3, paddingLeft: 10 },
  grantTitle: { fontSize: 12.5, fontWeight: "600" },
  loadingBox: { alignItems: "center", gap: 8, paddingVertical: 32 },
  muted: { fontSize: 12.5, textAlign: "center" },
  errorText: { fontSize: 12.5 },
});
