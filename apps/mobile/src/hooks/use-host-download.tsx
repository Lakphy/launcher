import type { LauncherClient } from '@launcher/client';
import { useEffect, useRef, useState } from 'react';
import { ActivityIndicator, Modal, Platform, Pressable, Text, View } from 'react-native';

import { useTheme } from '@/hooks/use-theme';
import { downloadToDirectory, pickerCancelled } from '@/lib/device-transfer';

export function useHostDownload(client: LauncherClient | null, target: string) {
  const theme = useTheme();
  const active = useRef<AbortController | null>(null);
  const [percent, setPercent] = useState<number | null>(null);
  useEffect(() => {
    setPercent(null);
    return () => {
      active.current?.abort();
      active.current = null;
    };
  }, [client, target]);

  async function start(source: string | (() => Promise<string>)) {
    if (!client || active.current) return;
    if (Platform.OS === 'web') throw new Error('Use the Launcher web client to download files.');
    const task = new AbortController();
    const generation = client.generation;
    active.current = task;
    try {
      const [path, { Directory }] = await Promise.all([typeof source === 'string' ? source : source(), import('expo-file-system')]);
      if (task.signal.aborted || generation !== client.generation) return;
      const parent = await Directory.pickDirectoryAsync();
      if (task.signal.aborted || generation !== client.generation) return;
      setPercent(0);
      await downloadToDirectory(client, path, parent, {
        signal: task.signal,
        progress(done, total) {
          if (active.current === task && !task.signal.aborted) setPercent(Math.floor(100 * done / total));
        },
      });
    } catch (error) {
      if (!task.signal.aborted && !pickerCancelled(error)) throw error;
    } finally {
      if (active.current === task) {
        active.current = null;
        setPercent(null);
      }
    }
  }

  function cancel() {
    active.current?.abort();
    setPercent(null);
  }
  return {
    start,
    controls: percent === null ? null : (
      <Modal transparent animationType="none" onRequestClose={cancel}>
        <View style={{ flex: 1, backgroundColor: 'rgba(0,0,0,0.28)', alignItems: 'center', justifyContent: 'center' }}>
          <View style={{ padding: 20, gap: 12, alignItems: 'center', borderRadius: 16, backgroundColor: theme.surface }}>
            <ActivityIndicator />
            <Text accessibilityRole="progressbar" accessibilityValue={{ min: 0, max: 100, now: percent }}
              style={{ color: theme.text }}>{percent === 100 ? 'Saving…' : `Downloading ${percent}%`}</Text>
            <Pressable accessibilityRole="button" onPress={cancel} style={{ padding: 12 }}>
              <Text style={{ fontWeight: '600', color: theme.text }}>Cancel download</Text>
            </Pressable>
          </View>
        </View>
      </Modal>
    ),
  };
}
