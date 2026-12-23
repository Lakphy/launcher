import { hostFileOwner, hostReadScope, EditorDraftSync, supportsEditorDrafts, fileOffset, isHostImagePath, resolveHostFile, supportsHostFiles, type FileLocation } from '@launcher/client';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useMemo, useRef, useState, useSyncExternalStore, type ComponentRef } from 'react';
import { ActivityIndicator, Alert, Pressable, StyleSheet, Text, TextInput, View } from 'react-native';

import { HostImage } from './host-link';
import { MonoFont } from '@/constants/theme';
import { useTheme } from '@/hooks/use-theme';
import { daemonKeys, readWorkspaceTextFile, saveWorkspaceTextAs, writeWorkspaceTextFile } from '@/lib/daemon-api';
import { useDaemon } from '@/lib/daemon-context';
import { useHostDownload } from '@/hooks/use-host-download';

export type FileTarget = { path: string; location?: FileLocation; directory?: string };
type Document = { content: string; version?: string };

function confirmReplace(path: string) {
  return new Promise<boolean>((resolve) => {
    Alert.alert('Replace this file on the host?', path, [
      { text: 'Cancel', style: 'cancel', onPress: () => resolve(false) },
      { text: 'Replace', style: 'destructive', onPress: () => resolve(true) },
    ], { cancelable: true, onDismiss: () => resolve(false) });
  });
}

export function HostTextEditor({ root, target, moved, onBack, onDirty }: {
  moved: boolean;
  root: string;
  target: FileTarget;
  onBack: () => void;
  onDirty: (dirty: boolean) => void;
}) {
  const { client, activeProfile, phase } = useDaemon();
  const theme = useTheme();
  const cache = useQueryClient();
  const { path, location } = target;
  const download = useHostDownload(client, path);
  const profile = activeProfile?.id ?? 'disconnected';
  const owner = hostFileOwner(client);
  const openedBy = useRef<string | null>(null);
  if (client && !openedBy.current) openedBy.current = owner;
  const scope = hostReadScope(client);
  const key = [...daemonKeys.workspaceFile(profile, root, path), ...scope];
  const changedHost = openedBy.current !== null && openedBy.current !== owner;
  const raster = isHostImagePath(path);
  const connected = Boolean(client && !changedHost && phase === 'connected');
  const [draft, setDraft] = useState<Document | null>(null);
  const [saving, setSaving] = useState(false);
  const [destination, setDestination] = useState<string | null>(null);
  const [message, setMessage] = useState('');
  const busy = useRef(false);
  const file = useQuery({
    queryKey: key,
    queryFn: () => readWorkspaceTextFile(client!, root, path),
    enabled: connected && !raster,
    retry: false,
  });
  const document = draft ?? file.data;
  const conflict = Boolean(draft && (moved || changedHost || file.isError || draft.version !== file.data?.version));
  const canEdit = Boolean(!changedHost && document?.version && client?.daemonInfo?.capabilities.includes('versionedFiles'));
  const sync = useMemo(
    () => canEdit && supportsEditorDrafts(client) && connected && !raster
      ? new EditorDraftSync(client, root, path) : undefined,
    [client, client?.generation, connected, canEdit, raster, root, path],
  );
  useEffect(() => {
    if (!sync) return;
    if (draft?.version) sync.schedule(draft.content, draft.version);
    sync.start();
    return () => { void sync.flush(); };
  }, [sync]);
  const syncState = useSyncExternalStore(
    sync?.subscribe ?? (() => () => {}), sync?.getSnapshot ?? (() => undefined),
  );
  const input = useRef<ComponentRef<typeof TextInput>>(null);
  const jumped = useRef<FileLocation | null>(null);
  useEffect(() => {
    if (!location || !document || jumped.current === location) return;
    const offset = fileOffset(document.content, location);
    const frame = requestAnimationFrame(() => {
      if (input.current) {
        jumped.current = location;
        input.current.setSelection(offset, offset);
      }
    });
    return () => cancelAnimationFrame(frame);
  }, [location, document]);

  function leave() {
    if (busy.current) return;
    if (!draft) return onBack();
    Alert.alert('Discard unsaved changes?', path, [
      { text: 'Keep editing', style: 'cancel' },
      { text: 'Discard', style: 'destructive', onPress: () => {
        void sync?.discardLocal();
        onBack();
      } },
    ]);
  }

  async function save(copy: boolean) {
    if (busy.current || !connected || !client || !document || (!copy && (!draft || !draft.version || conflict))) return;
    const nextPath = copy ? destination : path;
    if (!nextPath?.trim()) return;
    if (copy && nextPath === path) {
      setMessage('Choose a different path for the copy.');
      return;
    }
    const generation = client.generation;
    busy.current = true;
    setSaving(true);
    setMessage('');
    try {
      const version = copy
        ? await saveWorkspaceTextAs(client, root, nextPath, document.content, () => confirmReplace(nextPath))
        : await writeWorkspaceTextFile(client, root, path, document.content, document.version!);
      if (!version || client.generation !== generation) return;
      const queryKey = [...daemonKeys.workspaceFile(profile, root, nextPath), ...scope];
      await cache.cancelQueries({ queryKey, exact: true });
      if (!client.connected || client.generation !== generation || hostFileOwner(client) !== openedBy.current) return;
      cache.setQueryData(queryKey, { content: document.content, version });
      if (!copy) {
        void sync?.saved(document.content, version);
        setDraft(null);
        onDirty(false);
      }
      setDestination(null);
      setMessage(copy ? 'Copy saved on host. Original unchanged.' : 'Saved on host.');
      void cache.invalidateQueries({ queryKey: ['daemon', profile, 'workspace-tree', root] });
      void cache.invalidateQueries({ queryKey: ['daemon', profile, 'workspace-diff', root] });
    } catch (error) {
      setMessage(error instanceof Error ? error.message : String(error));
      if (!copy) void file.refetch();
    } finally {
      busy.current = false;
      setSaving(false);
    }
  }

  const action = (label: string, onPress: () => void, disabled = false) => (
    <Pressable accessibilityRole="button" disabled={disabled || saving} hitSlop={4} onPress={onPress}>
      <Text style={[styles.button, { color: disabled || saving ? theme.textTertiary : theme.accent }]}>{label}</Text>
    </Pressable>
  );
  return (
    <View style={styles.fill}>
      <View style={styles.row}>
        {action('‹ Files', leave)}
        <Text numberOfLines={1} style={[styles.fill, { color: theme.text }]}>{path}</Text>
        {saving && <ActivityIndicator />}
        {!raster && action('Save', () => void save(false), !draft || conflict || !connected || !canEdit)}
      </View>
      <View style={styles.row}>
        {!raster && action('Refresh', () => void file.refetch(), !connected || file.isFetching)}
        {!raster && action('Save as…', () => setDestination(path), !connected || !document || !supportsHostFiles(client))}
        {action('Download', () => {
          if (client) void download.start(() => resolveHostFile(client, root, { kind: 'file', path }).then((file) => file.path))
            .catch((error) => setMessage(String(error)));
        }, !connected || !supportsHostFiles(client))}
      </View>
      {download.controls}
      {sync && syncState?.available ? (
        <View style={styles.row}>
          <Text style={[styles.fill, { color: theme.textSecondary }]}>
            {syncState.available.baseVersion === file.data?.version ? 'Host draft available' : 'Host draft from an older file version'}
          </Text>
          {action('Restore', () => {
            const restored = sync.restore();
            if (!restored) return;
            if (restored.content === file.data?.content) {
              void sync.discardLocal();
              return;
            }
            setDraft({ content: restored.content, version: restored.baseVersion });
            onDirty(true);
          }, Boolean(draft))}
          {action('Discard', () => Alert.alert('Discard this host draft?', 'This affects all devices.', [
            { text: 'Cancel', style: 'cancel' },
            { text: 'Discard', style: 'destructive', onPress: sync.discardAvailable },
          ]))}
        </View>
      ) : syncState?.status === 'failed' ? (
        <View style={styles.row}>
          <Text style={[styles.fill, { color: theme.textSecondary }]}>Draft sync failed. {syncState.error}</Text>
          {action('Retry', () => sync?.retry())}
        </View>
      ) : syncState?.status === 'saved' && draft ? (
        <Text style={[styles.notice, { color: theme.textSecondary }]}>Draft saved on host</Text>
      ) : null}
      {destination !== null && (
        <View style={styles.row}>
          <TextInput style={[styles.fill, { color: theme.text }]} accessibilityLabel="Workspace path for copy"
            autoFocus selectTextOnFocus autoCapitalize="none" autoCorrect={false} editable={!saving}
            value={destination} onChangeText={setDestination} onSubmitEditing={() => void save(true)} />
          {action('Cancel', () => setDestination(null))}
          {action('Save copy', () => void save(true), !destination.trim() || !connected)}
        </View>
      )}
      {conflict || file.isError || message || !connected || (document && !canEdit) ? (
        <Text selectable accessibilityLiveRegion="polite" style={[styles.notice, { color: theme.textSecondary }]}>
          {moved || changedHost ? 'This editor belongs to another workspace or host. Your changes have not been saved to the new file.'
            : conflict ? 'The file changed or is unavailable. Your edits are preserved. Save a copy or discard to reload.'
            : file.isError ? file.error.message : !connected ? 'Disconnected' : message || 'Read only'}
        </Text>
      ) : null}
      {raster ? (
        <HostImage hostPath url={path} accessibilityLabel={path} resizeMode="contain" style={styles.fill} />
      ) : document ? (
        <TextInput
          ref={input}
          accessibilityLabel={path}
          multiline
          autoCorrect={false}
          autoCapitalize="none"
          spellCheck={false}
          textAlignVertical="top"
          editable={canEdit && !saving && !moved}
          style={[styles.fill, styles.text, { color: theme.text }]}
          value={document.content}
          onChangeText={(content) => {
            // All changes retain the version of the original bytes. Query
            // refreshes must never silently rebase a dirty editor.
            if (busy.current) return;
            const next = content === file.data?.content ? null : { ...document, content };
            if (document.version) sync?.schedule(next?.content ?? null, document.version);
            setDraft(next);
            onDirty(Boolean(next));
            setMessage('');
          }}
        />
      ) : file.isPending && connected ? <ActivityIndicator /> : null}
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1, minHeight: 0 },
  row: { flexDirection: 'row', alignItems: 'center', gap: 12, paddingHorizontal: 14, minHeight: 44 },
  button: { fontSize: 15, fontWeight: '600', paddingVertical: 10 },
  notice: { paddingHorizontal: 14, paddingBottom: 6 },
  text: { fontFamily: MonoFont, fontSize: 14, paddingHorizontal: 14, paddingBottom: 12 },
});
