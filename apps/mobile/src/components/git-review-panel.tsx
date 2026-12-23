import { BottomSheetFlatList } from '@expo/ui/community/bottom-sheet';
import { hostReadScope, type LauncherClient } from '@launcher/client';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useLayoutEffect, useMemo, useRef, useState } from 'react';
import { ActivityIndicator, Pressable, StyleSheet, Text, TextInput, View } from 'react-native';

import { useTheme } from '@/hooks/use-theme';
import { daemonKeys } from '@/lib/daemon-api';
import { GitReview, gitReviewFailure, type Confirmation, type IndexEntry } from '@/lib/git-review';

const labels = { commit: 'Commit staged', commitPush: 'Commit and push', push: 'Push', discard: 'Discard' };

export function GitReviewPanel({ client, profileId, cwd, repository, close }: {
  client: LauncherClient;
  profileId: string;
  cwd: string;
  repository: string;
  close: () => void;
}) {
  const theme = useTheme();
  const cache = useQueryClient();
  const current = useRef<GitReview | null>(null);
  const git = useMemo(() => {
    const review: GitReview = new GitReview(client, cwd, repository, () => current.current === review);
    return review;
  }, [client, cwd, repository, client.generation]);
  useLayoutEffect(() => {
    current.current = git;
    return () => { git.cancel(); current.current = null; };
  }, [git]);
  const [message, setMessage] = useState('');
  const [notice, setNotice] = useState('');
  const [preview, setPreview] = useState<Confirmation>();
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const index = useQuery({
    queryKey: ['daemon', profileId, 'git-index', cwd, repository, ...hostReadScope(client)],
    queryFn: () => git.changes(),
    retry: false,
    gcTime: 0,
    refetchOnWindowFocus: false,
  });

  async function run(operation: () => Promise<Confirmation | void>, write = false) {
    if (pending.current || !git.current()) return;
    pending.current = true;
    setBusy(true);
    setNotice('');
    setPreview(undefined);
    try {
      const confirmation = await operation();
      if (confirmation && git.current()) setPreview(confirmation);
    } catch (error) {
      if (git.current()) setNotice(gitReviewFailure(error));
    } finally {
      if (write && git.current()) {
        for (const key of ['workspace-diff', 'workspace-tree', 'workspace-file']) {
          void cache.invalidateQueries({ queryKey: ['daemon', profileId, key, cwd] });
        }
        void cache.invalidateQueries({ queryKey: daemonKeys.branches(profileId, cwd) });
        void index.refetch();
      }
      pending.current = false;
      setBusy(false);
    }
  }

  function confirm(plan: Confirmation) {
    void run(async () => {
      const result = await git.apply(plan);
      if (!git.current()) return;
      if (plan.action === 'commit' || plan.action === 'commitPush') setMessage('');
      setNotice(result === 'pushTargetChanged' ? 'Committed. The push target changed. Check the destination before pushing.'
        : result === 'pushFailed' ? 'Committed. Push failed. Retry the push without committing again.'
        : plan.action === 'discard' ? 'Changes discarded.' : plan.action === 'push' ? 'Pushed.'
        : plan.action === 'commit' ? 'Committed.' : 'Committed and pushed.');
    }, true);
  }

  const button = (label: string, action: () => void, destructive = false, disabled = false) => (
    <Pressable key={label} accessibilityRole="button" disabled={busy || disabled} onPress={action}
      style={styles.button}>
      <Text style={{ fontWeight: '600', color: busy || disabled ? theme.textTertiary :
        destructive ? theme.danger : theme.accent }}>{label}</Text>
    </Pressable>
  );
  const ready = !index.isFetching && !index.isError;
  const rows = index.data ?? [];
  const commitDisabled = !ready || !message.trim() || !rows.some((file) => file.staged);
  const discard = preview?.action === 'discard' ? preview : undefined;
  return (
    <View style={styles.fill}>
      <View style={[styles.row, { borderBottomColor: theme.border }]}>
        {button('‹ Review', close)}
        <Text selectable style={[styles.fill, { color: theme.text }]}>{repository}</Text>
        {busy || index.isFetching ? <ActivityIndicator /> :
          !preview && button('Refresh', () => void index.refetch())}
      </View>
      {notice ? <Text accessibilityLiveRegion="polite" style={[styles.note, { color: theme.text }]}>{notice}</Text> : null}
      {preview ? (
        <>
          <Text selectable style={[styles.note, { color: theme.text }]}>
            {preview.action === 'discard'
              ? (preview.scope === 'unstaged' ? 'Discard unstaged edits and remove untracked files. Staged changes will remain.'
                : 'Discard staged and unstaged edits and remove untracked files.') +
                ' This cannot be undone. Affected paths (' + preview.paths.length + ')'
              : [preview.snapshot.branch, preview.action !== 'commit' && '→ ' + preview.snapshot.push_destination,
                  preview.action !== 'push' && '(staged +' + preview.snapshot.staged_additions + ' −' + preview.snapshot.staged_deletions + ')',
                  preview.message && '\n' + preview.message].filter(Boolean).join(' ')}
          </Text>
          {discard && (
            <BottomSheetFlatList<string> data={discard.paths} keyExtractor={path => path}
              renderItem={({ item }) => <Text selectable style={[styles.note, { color: theme.text }]}>{JSON.stringify(item)}</Text>} />
          )}
          <View style={styles.row}>
            {button('Cancel', () => { git.cancel(); setPreview(undefined); })}
            {button(labels[preview.action], () => confirm(preview), Boolean(discard))}
          </View>
        </>
      ) : (
        <>
          {index.isError && (
            <Text accessibilityLiveRegion="polite" style={[styles.note, { color: theme.danger }]}>
              Could not load the host Git index. {gitReviewFailure(index.error)}
            </Text>
          )}
          {!git.pushOnly && (
            <TextInput accessibilityLabel="Commit message" placeholder="Commit message" placeholderTextColor={theme.textTertiary}
              autoCorrect={false} editable={!busy} value={message} onChangeText={setMessage}
              style={[styles.input, { color: theme.text, backgroundColor: theme.overlay }]} />
          )}
          <View style={styles.row}>
            {!git.pushOnly && button('Commit…', () => void run(() => git.prepareCommit('commit', message)), false, commitDisabled)}
            {!git.pushOnly && button('Commit and push…', () => void run(() => git.prepareCommit('commitPush', message)), false, commitDisabled)}
            {button(git.pushOnly ? 'Retry push…' : 'Push…', () => void run(() => git.prepareCommit('push', '')))}
          </View>
          {!git.pushOnly && ready && rows.length > 0 && (
            <View style={styles.row}>
              {rows.some(file => file.unstaged) && button('Discard unstaged…',
                () => void run(() => git.prepareDiscard(null, 'unstaged')), true)}
              {button('Discard all…', () => void run(() => git.prepareDiscard(null, 'all')), true)}
            </View>
          )}
          {!git.pushOnly && ready && (
            <BottomSheetFlatList<IndexEntry> data={rows} keyExtractor={file => file.path}
              renderItem={({ item }) => (
                <View style={[styles.item, { borderColor: theme.border }]}>
                  <Text selectable style={{ color: theme.text }}>{JSON.stringify(item.path)}</Text>
                  <View style={styles.row}>
                    {item.unstaged && button('Stage', () => void run(() => git.stage(item.path, true), true))}
                    {item.staged && button('Unstage', () => void run(() => git.stage(item.path, false), true))}
                    {item.unstaged && button('Discard unstaged…',
                      () => void run(() => git.prepareDiscard(item.path, 'unstaged')), true)}
                    {item.staged && button('Discard all edits…',
                      () => void run(() => git.prepareDiscard(item.path, 'all')), true)}
                  </View>
                </View>
              )} />
          )}
        </>
      )}
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  row: { flexDirection: 'row', flexWrap: 'wrap', alignItems: 'center', paddingHorizontal: 12, columnGap: 14 },
  button: { minHeight: 44, justifyContent: 'center' },
  note: { paddingHorizontal: 14, paddingVertical: 8 },
  item: { borderTopWidth: StyleSheet.hairlineWidth, paddingTop: 10, paddingHorizontal: 14 },
  input: { marginHorizontal: 14, borderRadius: 8, paddingHorizontal: 10, minHeight: 44 },
});
