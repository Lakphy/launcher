import * as Haptics from 'expo-haptics';
import { router, Stack } from 'expo-router';
import { navigateBack } from '@/components/screen-header';
import { useEffect, useState, useSyncExternalStore } from 'react';
import { activeUpdate, type ServiceController } from '@launcher/client';
import {
  Alert,
  Pressable,
  ScrollView,
  StyleSheet,
  Text,
  View,
} from 'react-native';

import { AppSymbol } from '@/components/app-symbol';
import { ConnectionBanner } from '@/components/connection-banner';
import { DaemonList } from '@/components/daemon-list';
import { NativeTint } from '@/constants/theme';
import { useTheme } from '@/hooks/use-theme';
import { useDaemon } from '@/lib/daemon-context';
import type { DaemonProfile } from '@/lib/daemon-profile';

export default function DaemonsScreen() {
  const theme = useTheme();
  const daemon = useDaemon();
  const [selectingId, setSelectingId] = useState<string | null>(null);

  async function select(profile: DaemonProfile) {
    if (selectingId) return;
    if (profile.id === daemon.activeProfile?.id) {
      navigateBack();
      return;
    }
    setSelectingId(profile.id);
    try {
      await Haptics.selectionAsync();
      const connected = await daemon.selectProfile(profile.id);
      if (connected) navigateBack();
      else await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error);
    } finally {
      setSelectingId(null);
    }
  }

  return (
    <View style={[styles.screen, { backgroundColor: theme.background }]}>
      <Stack.Screen
        options={{
          headerRight: () => (
            <Pressable
              accessibilityLabel="Add daemon"
              accessibilityRole="button"
              hitSlop={10}
              onPress={() => router.push('/daemon-editor')}>
              <AppSymbol
                name={{ ios: 'plus', android: 'add', web: 'add' }}
                size={21}
                tintColor={NativeTint}
              />
            </Pressable>
          ),
          unstable_headerRightItems: () => [{
            type: 'button',
            accessibilityLabel: 'Add daemon',
            icon: { type: 'sfSymbol', name: 'plus' },
            label: 'Add daemon',
            onPress: () => router.push('/daemon-editor'),
          }],
        }}
      />
      <ScrollView
        contentInsetAdjustmentBehavior="automatic"
        contentContainerStyle={styles.listContent}
        showsVerticalScrollIndicator={false}>
        <ConnectionBanner />
        {daemon.profiles.length ? (
          <>
            <Text style={[styles.sectionTitle, { color: theme.textTertiary }]}>Daemons</Text>
            <DaemonList
              selectingId={selectingId}
              onEdit={(profile) => {
                router.push({ pathname: '/daemon-editor', params: { id: profile.id } });
              }}
              onSelect={(profile) => void select(profile)}
            />
            {daemon.client && daemon.phase === 'connected' && (
              <Pressable accessibilityRole="button" onPress={() => router.push('/provider-settings')}
                style={{ padding: 14, marginTop: 16, borderRadius: 14, backgroundColor: theme.surfaceMuted }}>
                <Text style={{ fontSize: 16, fontWeight: '600', color: theme.text }}>Provider settings</Text>
                <Text style={{ marginTop: 4, color: theme.textSecondary }}>Executables, skills and MCP on {daemon.activeProfile?.name}</Text>
              </Pressable>
            )}
            {daemon.client ? <ServicePanel service={daemon.client.service} /> : null}
            <View style={styles.footer}>
              <AppSymbol
                name={{ ios: 'key.horizontal', android: 'key', web: 'key' }}
                size={14}
                tintColor={theme.textTertiary}
              />
              <Text style={[styles.footerText, { color: theme.textTertiary }]}>
                Only the selected daemon stays connected. Credentials are protected by the device
                keychain and never pass through a Launcher service.
              </Text>
            </View>
          </>
        ) : (
          <View style={styles.empty}>
            <Text style={[styles.emptyTitle, { color: theme.text }]}>No saved daemons</Text>
            <Text style={[styles.emptyBody, { color: theme.textSecondary }]}>
              Add the address and token shown in Launcher Desktop → Settings → launcher-daemon.
            </Text>
          </View>
        )}
      </ScrollView>
    </View>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  listContent: { paddingBottom: 36, paddingHorizontal: 16 },
  sectionTitle: {
    fontSize: 13,
    fontWeight: '500',
    marginBottom: 7,
    marginLeft: 12,
    marginTop: 14,
    textTransform: 'uppercase',
  },
  footer: {
    alignItems: 'flex-start',
    flexDirection: 'row',
    gap: 8,
    marginHorizontal: 12,
    marginTop: 14,
  },
  footerText: { flex: 1, fontSize: 12, lineHeight: 17 },
  empty: { alignItems: 'center', paddingHorizontal: 40, paddingTop: 100 },
  emptyTitle: { fontSize: 18, fontWeight: '700' },
  emptyBody: { fontSize: 14, lineHeight: 20, marginTop: 8, maxWidth: 320, textAlign: 'center' },
});

function ServicePanel({service}: {service: ServiceController}) {
  const theme = useTheme();
  const {status, update, error, paused, busy, lastSeenAt} = useSyncExternalStore(service.subscribe,service.snapshot);
  useEffect(() => {void service.refresh();},[service]);
  function confirmUpdate(mode: 'now' | 'whenIdle') {
    if (!update || !status?.instanceId) return;
    const title = mode === 'now' ? 'Update now' : 'Update when idle';
    Alert.alert(title, [
      service.address, status.instanceId,
      `Daemon / Manager / CLI · ${status.runningVersion ?? '—'} → ${update.latestEligible}`,
      update.targetDigest,
    ].join('\n'), [
      {text: 'Cancel', style: 'cancel'},
      {text: title, onPress: () => void service.apply(mode, update)},
    ]);
  }
  const button = (label:string, action:()=>Promise<void> | void) => (
    <Pressable accessibilityRole="button" accessibilityState={{disabled:busy}} disabled={busy}
      onPress={() => void action()} style={{minHeight:44,justifyContent:'center',paddingHorizontal:10}}>
      <Text style={{color:busy?theme.textSecondary:NativeTint}}>{label}</Text>
    </Pressable>
  );
  return <View style={{marginTop:20,gap:6}}>
    <Text style={[styles.sectionTitle,{color:theme.textTertiary}]}>Service updates</Text>
    <Text style={{color:theme.text}}>Daemon {status?.runningVersion ?? '—'} · Manager {status?.managerVersion ?? '—'} · CLI {status?.serverCliVersion ?? '—'}</Text>
    {!status?.runningVersion && status?.lastHealthy && (
      <Text style={{color:theme.textSecondary}}>Last healthy daemon {status.lastHealthy.runningVersion} at {new Date(status.lastHealthy.checkedAt * 1000).toLocaleString()}</Text>
    )}
    {!status?.runningVersion && status?.daemonVersion && (
      <Text style={{color:theme.textSecondary}}>daemonVersion {status.daemonVersion}</Text>
    )}
    <Text selectable style={{color:theme.textSecondary}}>{status?.instanceId} {status?.buildId}</Text>
    <Text accessibilityLiveRegion="polite" style={{color:theme.textSecondary}}>
      {update?.updateAvailable === false ? 'This service is up to date.' : ''}
      {update?.latestEligible ?? update?.targetVersion} {update?.state} {update?.error}
      {update?.blockers?.map((entry) => ' · '+entry.kind+' × '+(entry.count ?? 1))}
      {paused ? ' · Disconnected temporarily for the update.' : ''}
      {error === 'clientBusy' ? 'Wait for active work and pending saves to finish.'
        : error === 'updateSourceUnavailable' ? 'The service has no configured update source or cannot reach it.'
        : error === 'connectionFailed' || error === 'timeout' ? 'The service is unreachable. Its current status is unknown.' : error}
    </Text>
    {lastSeenAt && <Text style={{color:theme.textSecondary}}>Last response at {new Date(lastSeenAt).toLocaleString()}</Text>}
    <View style={{flexDirection:'row',flexWrap:'wrap'}}>
      {button('Refresh status', service.refresh)}
      {status?.instanceId && !activeUpdate(update) && button('Check for updates',service.check)}
      {update?.latestEligible && update.planId && update.canApplyNow && button('Update now',()=>confirmUpdate('now'))}
      {update?.latestEligible && update.planId && update.canSchedule && button('Update when idle',()=>confirmUpdate('whenIdle'))}
      {activeUpdate(update) && update?.canCancel !== false && button('Cancel scheduled update', () => service.cancel(update?.operationId))}
    </View>
  </View>;
}
