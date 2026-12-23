import { useInfiniteQuery, useQueryClient } from '@tanstack/react-query';
import { browseHostDirectory, hostFileOwner, type Project, type WorkingTreeEntry } from '@launcher/client';
import * as Haptics from 'expo-haptics';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ActivityIndicator,
  FlatList,
  KeyboardAvoidingView,
  Modal,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
} from 'react-native';
import { SafeAreaView } from 'react-native-safe-area-context';

import { AppSymbol } from './app-symbol';
import { Radius, Spacing } from '@/constants/theme';
import { useTheme } from '@/hooks/use-theme';
import {
  createProjectlessWorkspace,
  daemonKeys,
  persistProject,
  type TaskState,
} from '@/lib/daemon-api';
import { useDaemon } from '@/lib/daemon-context';

type PickerProps = { visible: boolean; onDismiss: () => void; workspacePath?: string | null };
type ProjectProps = PickerProps & { onSelect: (project: Project) => void };
type PathProps = PickerProps & {
  mode: 'attachment' | 'file' | 'directory';
  onSelect: (path: string) => void;
};

export function RemoteProjectPicker(props: ProjectProps) {
  return props.visible ? <HostPicker {...props} mode="project" /> : null;
}

export function RemotePathPicker(props: PathProps) {
  return props.visible ? <HostPicker {...props} /> : null;
}

function HostPicker(props: PathProps | (ProjectProps & { mode: 'project' })) {
  const { visible, onDismiss, mode, workspacePath } = props;
  const theme = useTheme();
  const daemon = useDaemon();
  const queryClient = useQueryClient();
  const profileId = daemon.activeProfile?.id ?? 'disconnected';
  const [path, setPath] = useState<string | null>(workspacePath ?? null);
  const [pathDraft, setPathDraft] = useState(workspacePath ?? '');
  const [filter, setFilter] = useState('');
  const [hidden, setHidden] = useState(false);
  const [submitting, setSubmitting] = useState<'folder' | 'empty' | null>(null);
  const [error, setError] = useState<string | null>(null);
  const connected = daemon.phase === 'connected' && Boolean(daemon.client);
  const generation = daemon.client?.generation;
  const owner = hostFileOwner(daemon.client);
  const active = useRef(0);
  useEffect(() => () => { active.current++; }, [profileId, generation, daemon.client, workspacePath]);
  const directory = useInfiniteQuery({
    queryKey: [...daemonKeys.directory(profileId, path), owner, generation, mode, filter, hidden],
    initialPageParam: null as string | null,
    queryFn: ({ pageParam }) => browseHostDirectory(daemon.client!, path, filter, hidden,
      mode === 'project' || mode === 'directory', pageParam),
    getNextPageParam: (page) => page.next_cursor,
    enabled: connected,
    retry: false,
    gcTime: 0,
    refetchOnWindowFocus: false,
  });
  const current = connected && !directory.isError ? directory.data?.pages[0] : undefined;
  const entries = useMemo(() => directory.data?.pages.flatMap((page) => page.entries) ?? [],
    [directory.data]);

  useEffect(() => {
    setPath(workspacePath ?? null);
    setPathDraft(workspacePath ?? '');
    setError(null);
    setFilter('');
  }, [profileId, owner, workspacePath, mode]);

  useEffect(() => {
    if (current?.path) setPathDraft((typed) => typed === (path ?? "") ? current.path : typed);
  }, [current?.path, path]);

  function visit(next: string | null) {
    if (submitting) return;
    setError(null);
    setFilter('');
    setPathDraft(next ?? '');
    if (path === next && !filter) void directory.refetch();
    setPath(next);
  }

  function choosePath(target: string) {
    if (props.mode === 'project' || !current || current.path !== pathDraft || !connected
        || generation !== daemon.client?.generation || owner !== hostFileOwner(daemon.client)) return;
    props.onSelect(target);
    onDismiss();
  }

  async function saveProject(path: string) {
    if (!daemon.client) throw new Error('launcher-daemon is disconnected');
    const request = active.current;
    const saved = await persistProject(daemon.client, { path });
    if (request !== active.current || props.mode !== 'project' || generation !== daemon.client.generation) return;
    queryClient.setQueryData<TaskState>(daemonKeys.taskState(profileId), saved.taskState);
    props.onSelect(saved.project);
    onDismiss();
    await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success);
  }

  async function addFolder() {
    const target = current?.path;
    if (!target || submitting || !connected || generation !== daemon.client?.generation) return;
    if (mode !== 'project') return choosePath(target);
    setSubmitting('folder');
    setError(null);
    try {
      await saveProject(target);
    } catch (cause) {
      setError(errorMessage(cause));
      await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error);
    } finally {
      setSubmitting(null);
    }
  }

  async function addEmptyWorkspace() {
    if (!daemon.client || !connected || submitting) return;
    const request = active.current;
    setSubmitting('empty');
    setError(null);
    try {
      const cwd = await createProjectlessWorkspace(daemon.client);
      if (request !== active.current || generation !== daemon.client.generation) return;
      await saveProject(cwd);
    } catch (cause) {
      setError(errorMessage(cause));
      await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error);
    } finally {
      setSubmitting(null);
    }
  }

  return (
    <Modal
      animationType="slide"
      onRequestClose={() => { if (!submitting) onDismiss(); }}
      presentationStyle="pageSheet"
      visible={visible}>
      <KeyboardAvoidingView
        behavior={Platform.OS === 'ios' ? 'padding' : undefined}
        style={[styles.screen, { backgroundColor: theme.background }]}>
        <SafeAreaView edges={['top', 'bottom']} style={styles.screen}>
          <View style={[styles.header, { borderBottomColor: theme.separator }]}>
            <Pressable
              accessibilityRole="button"
              disabled={Boolean(submitting)}
              hitSlop={8}
              onPress={onDismiss}
              style={({ pressed }) => [styles.headerButton, { opacity: pressed ? 0.5 : 1 }]}>
              <Text style={[styles.headerButtonText, { color: theme.accent }]}>Cancel</Text>
            </Pressable>
            <Text style={[styles.title, { color: theme.text }]}>{mode === 'project' ? 'Choose Project' : 'Choose on host'}</Text>
            <Pressable
              accessibilityLabel="Select current folder"
              accessibilityRole="button"
              disabled={mode === 'file' || !current?.path || current.path !== pathDraft || Boolean(submitting)}
              hitSlop={8}
              onPress={() => void addFolder()}
              style={({ pressed }) => [styles.headerButton, styles.headerButtonTrailing, { opacity: pressed ? 0.5 : 1 }]}>
              {submitting === 'folder'
                ? <ActivityIndicator color={theme.accent} size="small" />
                : <Text style={[styles.headerButtonText, { color: current?.path && mode !== 'file' ? theme.accent : theme.textTertiary }]}>{mode === 'project' ? 'Add' : mode === 'file' ? '' : 'Select'}</Text>}
            </Pressable>
          </View>

          <View style={styles.pathArea}>
            <View style={[styles.pathField, { backgroundColor: theme.surface }]}>
              <AppSymbol
                name={{ ios: 'folder', android: 'folder', web: 'folder' }}
                size={16}
                tintColor={theme.textTertiary}
              />
              <TextInput
                accessibilityLabel="Path on daemon host"
                autoCapitalize="none"
                autoCorrect={false}
                onChangeText={setPathDraft}
                onSubmitEditing={() => visit(pathDraft.trim() ? pathDraft : null)}
                placeholder="Path on daemon host"
                placeholderTextColor={theme.textTertiary}
                returnKeyType="go"
                selectTextOnFocus
                spellCheck={false}
                style={[styles.pathInput, { color: theme.text }]}
                value={pathDraft}
              />
              <Pressable
                accessibilityLabel="Open entered path"
                accessibilityRole="button"
                disabled={!pathDraft.trim() || Boolean(submitting)}
                hitSlop={8}
                onPress={() => visit(pathDraft.trim() ? pathDraft : null)}
                style={({ pressed }) => [styles.goButton, { opacity: pressed ? 0.45 : 1 }]}>
                <AppSymbol
                  name={{ ios: 'arrow.right.circle.fill', android: 'arrow_circle_right', web: 'arrow_circle_right' }}
                  size={22}
                  tintColor={pathDraft.trim() ? theme.accent : theme.textTertiary}
                />
              </Pressable>
            </View>
            <View style={[styles.pathField, { backgroundColor: theme.surface }]}>
              <TextInput
                accessibilityLabel="Filter host entries"
                placeholder="Filter this folder"
                placeholderTextColor={theme.textTertiary}
                value={filter}
                onChangeText={setFilter}
                autoCorrect={false}
                autoCapitalize="none"
                style={[styles.pathInput, { color: theme.text }]}
              />
              <Pressable accessibilityRole="checkbox" accessibilityState={{ checked: hidden }}
                onPress={() => setHidden(!hidden)} hitSlop={6}>
                <Text style={{ color: theme.accent }}>{hidden ? '✓ Hidden' : 'Show hidden'}</Text>
              </Pressable>
            </View>
            <View style={styles.locations}>
              <LocationButton
                label="Home"
                onPress={() => visit(current?.home ?? null)}
              />
              <LocationButton
                disabled={!current?.parent}
                icon={{ ios: 'arrow.up', android: 'arrow_upward', web: 'arrow_upward' }}
                label="Parent"
                onPress={() => visit(current?.parent ?? null)}
              />
              <LocationButton
                disabled={!current?.filesystem_root}
                icon={{ ios: 'internaldrive', android: 'hard_drive', web: 'hard_drive' }}
                label="File system"
                onPress={() => visit(current?.filesystem_root ?? null)}
              />
            </View>
          </View>

          {!connected || error || directory.error ? (
            <View accessibilityLiveRegion="polite" style={[styles.error, { backgroundColor: theme.accentSoft }]}>
              <Text style={[styles.errorText, { color: theme.danger }]}>
                {!connected ? 'Disconnected' : error ?? errorMessage(directory.error)}
              </Text>
              {connected && directory.error ? (
                <Pressable accessibilityRole="button" onPress={() => void directory.refetch()}>
                  <Text style={{ color: theme.accent }}>Refresh</Text>
                </Pressable>
              ) : null}
            </View>
          ) : null}

          <FlatList
            key={JSON.stringify([profileId, generation, path, filter, hidden])}
            data={current ? entries : []}
            onEndReached={() => {
              if (connected && directory.hasNextPage && !directory.isFetching && !directory.isError)
                void directory.fetchNextPage();
            }}
            ListFooterComponent={directory.isFetchingNextPage ? <ActivityIndicator /> : undefined}
            keyExtractor={(item) => item.absolutePath}
            contentContainerStyle={entries.length ? styles.list : styles.emptyList}
            keyboardDismissMode="interactive"
            keyboardShouldPersistTaps="handled"
            ListEmptyComponent={(
              <DirectoryEmpty loading={directory.isPending || directory.isFetching} />
            )}
            renderItem={({ item }) => <FolderRow entry={item} onOpen={() =>
              item.isDir ? visit(item.absolutePath) : choosePath(item.absolutePath)} />}
            showsVerticalScrollIndicator={false}
          />

          <View style={[styles.footer, { borderTopColor: theme.separator }]}>
            {mode === 'project' && <Pressable
              accessibilityHint="Creates a private workspace on the daemon host"
              accessibilityRole="button"
              disabled={Boolean(submitting)}
              onPress={() => void addEmptyWorkspace()}
              style={({ pressed }) => [styles.emptyWorkspaceButton, { opacity: pressed ? 0.5 : 1 }]}>
              {submitting === 'empty' && <ActivityIndicator color={theme.textSecondary} size="small" />}
              <Text style={[styles.emptyWorkspaceText, { color: theme.textSecondary }]}>New empty workspace</Text>
            </Pressable>}
            <Text numberOfLines={1} style={[styles.footerPath, { color: theme.textTertiary }]}>
              {current?.path ?? 'Loading folder…'}
            </Text>
          </View>
        </SafeAreaView>
      </KeyboardAvoidingView>
    </Modal>
  );
}

function LocationButton({
  label,
  icon = { ios: 'house', android: 'home', web: 'home' },
  disabled = false,
  onPress,
}: {
  label: string;
  icon?: Parameters<typeof AppSymbol>[0]['name'];
  disabled?: boolean;
  onPress: () => void;
}) {
  const theme = useTheme();
  return (
    <Pressable
      accessibilityRole="button"
      disabled={disabled}
      onPress={onPress}
      style={({ pressed }) => [
        styles.locationButton,
        { backgroundColor: theme.surfaceMuted, opacity: disabled ? 0.35 : pressed ? 0.55 : 1 },
      ]}>
      <AppSymbol name={icon} size={13} tintColor={theme.textSecondary} />
      <Text style={[styles.locationText, { color: theme.textSecondary }]}>{label}</Text>
    </Pressable>
  );
}

function FolderRow({ entry, onOpen }: { entry: WorkingTreeEntry; onOpen: () => void }) {
  const theme = useTheme();
  return (
    <Pressable
      accessibilityHint={entry.isDir ? 'Opens this folder' : 'Selects this file'}
      accessibilityRole="button"
      onPress={onOpen}
      style={({ pressed }) => [
        styles.folderRow,
        { backgroundColor: pressed ? theme.backgroundSelected : theme.surface },
      ]}>
      <View style={[styles.folderIcon, { backgroundColor: theme.surfaceMuted }]}>
        <AppSymbol
          name={entry.isDir ? { ios: 'folder.fill', android: 'folder', web: 'folder' } : { ios: 'doc', android: 'draft', web: 'draft' }}
          size={18}
          tintColor={theme.textSecondary}
        />
      </View>
      <Text numberOfLines={1} style={[styles.folderName, { color: theme.text }]}>{entry.name}</Text>
      <AppSymbol
        name={{ ios: 'chevron.right', android: 'chevron_right', web: 'chevron_right' }}
        size={14}
        tintColor={theme.textTertiary}
      />
    </Pressable>
  );
}

function DirectoryEmpty({ loading }: { loading: boolean }) {
  const theme = useTheme();
  return (
    <View style={styles.empty}>
      {loading ? <ActivityIndicator color={theme.textTertiary} /> : (
        <View style={[styles.emptyIcon, { backgroundColor: theme.surfaceMuted }]}>
          <AppSymbol
            name={{ ios: 'folder', android: 'folder_open', web: 'folder_open' }}
            size={24}
            tintColor={theme.textTertiary}
          />
        </View>
      )}
      <Text style={[styles.emptyTitle, { color: theme.textSecondary }]}>
        {loading ? 'Loading folder…' : 'No matching items'}
      </Text>
    </View>
  );
}

function errorMessage(cause: unknown): string {
  return cause instanceof Error && cause.message.trim() ? cause.message : String(cause);
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  header: { alignItems: 'center', borderBottomWidth: StyleSheet.hairlineWidth, flexDirection: 'row', minHeight: 52, paddingHorizontal: 8 },
  headerButton: { justifyContent: 'center', minHeight: 44, minWidth: 64, paddingHorizontal: 8 },
  headerButtonTrailing: { alignItems: 'flex-end' },
  headerButtonText: { fontSize: 16, fontWeight: '600' },
  title: { flex: 1, fontSize: 17, fontWeight: '700', textAlign: 'center' },
  pathArea: { gap: 9, paddingHorizontal: Spacing.three, paddingTop: 13 },
  pathField: { alignItems: 'center', borderRadius: Radius.medium, flexDirection: 'row', minHeight: 45, paddingLeft: 12, paddingRight: 7 },
  pathInput: { flex: 1, fontSize: 14, minHeight: 44, paddingHorizontal: 9, paddingVertical: 8 },
  goButton: { alignItems: 'center', height: 36, justifyContent: 'center', width: 36 },
  locations: { flexDirection: 'row', gap: 7 },
  locationButton: { alignItems: 'center', borderRadius: Radius.pill, flexDirection: 'row', gap: 5, minHeight: 32, paddingHorizontal: 10 },
  locationText: { fontSize: 11.5, fontWeight: '600' },
  error: { borderRadius: Radius.medium, marginHorizontal: Spacing.three, marginTop: 11, padding: 10 },
  errorText: { fontSize: 12.5, fontWeight: '600', lineHeight: 17 },
  list: { gap: 7, padding: Spacing.three, paddingBottom: 28 },
  emptyList: { flexGrow: 1 },
  folderRow: { alignItems: 'center', borderRadius: Radius.medium, flexDirection: 'row', gap: 10, minHeight: 54, paddingHorizontal: 11 },
  folderIcon: { alignItems: 'center', borderRadius: Radius.small, height: 34, justifyContent: 'center', width: 34 },
  folderName: { flex: 1, fontSize: 14.5, fontWeight: '600' },
  empty: { alignItems: 'center', flex: 1, justifyContent: 'center', minHeight: 220 },
  emptyIcon: { alignItems: 'center', borderRadius: 18, height: 58, justifyContent: 'center', width: 58 },
  emptyTitle: { fontSize: 14, fontWeight: '600', marginTop: 12 },
  footer: { alignItems: 'center', borderTopWidth: StyleSheet.hairlineWidth, flexDirection: 'row', gap: 12, minHeight: 58, paddingHorizontal: Spacing.three },
  emptyWorkspaceButton: { alignItems: 'center', flexDirection: 'row', gap: 6, minHeight: 42 },
  emptyWorkspaceText: { fontSize: 12.5, fontWeight: '600' },
  footerPath: { flex: 1, fontSize: 10.5, textAlign: 'right' },
});
