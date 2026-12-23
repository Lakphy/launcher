import * as Clipboard from 'expo-clipboard';
import * as Haptics from 'expo-haptics';
import { MenuView, type MenuAction } from '@expo/ui/community/menu';
import { isHostPreview, openHostPreview, parseHostLink, resolveHostFile, supportsSubagentHistory } from '@launcher/client';
import { assistantResponseFooters } from '@launcher/client/transcript-presentation';
import {
  router,
  Stack,
  type NativeStackHeaderItem,
  type NativeStackNavigationOptions,
} from 'expo-router';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import {
  Alert,
  KeyboardAvoidingView,
  Linking,
  Platform,
  StyleSheet,
  Text,
  View,
} from 'react-native';

import { HostLinkContext, type LinkInput } from './host-link';
import type { FileTarget } from './host-text-editor';
import { ActivitySheetHost } from '@/components/activity-sheet';
import { ConnectionBanner } from '@/components/connection-banner';
import { MobileComposer } from '@/components/mobile-composer';
import { PROVIDER_MENU_ICONS } from '@/components/provider-menu-icons';
import { RenameDialog } from '@/components/rename-dialog';
import { ModelSheet, modelDisplayName, type ModelSelection } from '@/components/session-option-sheets';
import {
  HeaderAction,
  HeaderActionGroup,
  HeaderMenuTrigger,
  HeaderTitle,
  ScreenHeaderBackdrop,
  nativeHeaderButtons,
  navigateBack,
  useScreenHeaderInset,
  type HeaderActionSpec,
} from '@/components/screen-header';
import {
  TaskSurfaceSheet,
  type TaskSurface,
} from '@/components/task-surface-sheet';
import { useTaskDrawer } from '@/components/task-drawer';
import {
  TranscriptList,
  type TranscriptDevSample,
  type TranscriptListHandle,
} from '@/components/transcript-list';
import { SessionEmpty } from '@/components/transcript-rows';
import { useProviderModels, useSession, useTaskState, useWorkspaceBranches } from '@/hooks/use-daemon-data';
import { useTheme } from '@/hooks/use-theme';
import { useDaemon } from '@/lib/daemon-context';
import { gitWorkspacePath, sessionBusy, sessionCwd } from '@/lib/mobile-runtime';
import { useRuntime } from '@/lib/runtime-context';
import { displaySessionTitle } from '@/lib/session-presentation';
import { taskSurfaceCommands } from '@/lib/task-surfaces';

const TASK_MENU_COMMANDS = [
  { id: 'rename', title: 'Rename task', symbol: 'pencil', destructive: false },
  {
    id: 'copy-last-response',
    title: 'Copy last response',
    symbol: 'doc.on.doc',
    destructive: false,
  },
  {
    id: 'reload',
    title: 'Reload transcript',
    symbol: 'arrow.clockwise',
    destructive: false,
  },
  { id: 'delete', title: 'Delete task', symbol: 'trash', destructive: true },
] as const;

export function SessionView({
  sessionId,
  devPrompt,
}: {
  sessionId: string | undefined;
  /** Dev-only: auto-submit this prompt through the composer path once the
   * session loads — lets headless rigs exercise the exact user flow. */
  devPrompt?: string;
}) {
  const theme = useTheme();
  const daemon = useDaemon();
  const runtime = useRuntime();
  const { openTaskDrawer } = useTaskDrawer();
  const query = useSession(sessionId);
  const session = query.data;
  const taskState = useTaskState().data;
  const project = taskState?.projects.find((item) => item.id === session?.project_id);
  const reviewRoot = session && !query.isPlaceholderData
    ? gitWorkspacePath(project, taskState?.projectlessRoot, session)
    : null;
  const branches = useWorkspaceBranches(reviewRoot);
  const hasSubagents = Boolean(session && runtime.subagents[session.id]?.length);
  const hasHistory = Boolean(session && supportsSubagentHistory(daemon.client));
  const surfaceCommands = useMemo(
    () => taskSurfaceCommands(branches.data, hasSubagents, hasHistory),
    [branches.data, hasSubagents, hasHistory],
  );
  const canReview = Boolean(branches.data);
  const modelProbe = useProviderModels(session?.provider ?? null);
  const models = modelProbe.data?.models;
  const modelLabel = modelDisplayName(
    models,
    session?.model ?? models?.find((item) => item.is_default)?.id ?? models?.[0]?.id ?? null,
  );
  const modelIcon = session ? PROVIDER_MENU_ICONS[session.provider] : undefined;
  const [taskSurface, setTaskSurface] = useState<TaskSurface | null>(null);
  const [taskSurfaceOpen, setTaskSurfaceOpen] = useState(false);
  const [initialFile, setInitialFile] = useState<FileTarget>();
  const hostRoot = session && project ? sessionCwd(session, project) : undefined;
  const linkGeneration = useRef(0);
  useEffect(() => () => { linkGeneration.current++; }, [hostRoot, session?.id, daemon.client, daemon.phase]);
  const links = useMemo(() => ({
    root: hostRoot,
    open: (raw: LinkInput, base?: string) => {
      const target = typeof raw === 'string' ? parseHostLink(raw, base) : { kind: 'file' as const, path: raw.path, location: undefined };
      const id = ++linkGeneration.current;
      const client = daemon.client;
      const generation = client?.generation;
      const current = () => id === linkGeneration.current && generation === client?.generation;
      const open = async () => {
        if (target.kind === 'external' && !isHostPreview(target.url)) return Linking.openURL(target.url);
        if (!client || !hostRoot || !client.connected) throw new Error('The task workspace is unavailable.');
        if (target.kind === 'external') {
          const preview = await openHostPreview(client, target.url);
          if (!current()) return preview.close();
          try {
            await Linking.openURL(preview.href);
          } catch (error) {
            await preview.close().catch(() => {});
            throw error;
          }
          return;
        }
        if (target.kind !== 'file') throw new Error('Unsupported link.');
        const file = await resolveHostFile(client, hostRoot, target);
        if (!current()) return;
        setInitialFile(file.is_dir ? { path: file.relative_path, directory: file.path } :
          { path: file.relative_path, location: target.location });
        setTaskSurface('files');
        setTaskSurfaceOpen(true);
      };
      void open().catch((error) => {
        if (current()) Alert.alert('Cannot open link', error instanceof Error ? error.message : String(error));
      });
    },
  }), [hostRoot, daemon.client, session?.id]);
  const [modelSheetOpen, setModelSheetOpen] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [underHeader, setUnderHeader] = useState(false);
  const [mountedTranscriptSessionId, setMountedTranscriptSessionId] = useState<string | null>(null);
  const running = Boolean(session && sessionBusy(session));
  const listRef = useRef<TranscriptListHandle>(null);
  const headerInset = useScreenHeaderInset();
  const sessionRef = useRef(session);
  const queryRef = useRef(query);
  const runtimeRef = useRef(runtime);
  sessionRef.current = session;
  queryRef.current = query;
  runtimeRef.current = runtime;

  useEffect(() => {
    if (!session || daemon.phase !== 'connected') return;
    void runtime.attachSession(session).catch(() => {});
    // Re-runs when the session starts working (another client may have
    // started the runtime after this screen mounted).
  }, [daemon.phase, runtime.attachSession, session?.id, running]);

  // Transient task chrome belongs to one session. A route reuse must not show
  // the previous task's file, review, or terminal surface.
  useEffect(() => {
    setUnderHeader(false);
    setTaskSurfaceOpen(false);
    setTaskSurface(null);
    setInitialFile(undefined);
    setModelSheetOpen(false);
  }, [session?.id, daemon.activeProfile?.id, daemon.activeProfile?.address]);

  // Route/header/composer get the first commit by themselves. Transcript row
  // construction includes pipeline building and Markdown expansion, so doing
  // it in the route's first render delays the entire native screen appearing.
  // Two frames guarantee the lightweight task shell has painted before that
  // synchronous presentation work begins.
  useEffect(() => {
    const sessionId = session?.id;
    if (!sessionId) {
      setMountedTranscriptSessionId(null);
      return;
    }
    let mountFrame = 0;
    const shellFrame = requestAnimationFrame(() => {
      mountFrame = requestAnimationFrame(() => setMountedTranscriptSessionId(sessionId));
    });
    return () => {
      cancelAnimationFrame(shellFrame);
      if (mountFrame) cancelAnimationFrame(mountFrame);
    };
  }, [session?.id]);

  const probe = useDevProbe(Boolean(devPrompt));

  // Dev-only auto-submit: same path as the composer's send button.
  const devPromptSent = useRef(false);
  useEffect(() => {
    if (!devPrompt || devPromptSent.current) return;
    if (!session || query.isPlaceholderData) {
      probe.setStatus('waiting for session');
      return;
    }
    if (daemon.phase !== 'connected') {
      probe.setStatus(`daemon ${daemon.phase}`);
      return;
    }
    if (sessionBusy(session)) {
      probe.setStatus('session busy');
      return;
    }
    devPromptSent.current = true;
    probe.setStatus('submitting');
    listRef.current?.followNextGrowth();
    runtime.sendPrompt(session, devPrompt)
      .then(() => probe.setStatus('submitted'))
      .catch((cause) => probe.setStatus(`failed ${String(cause).slice(0, 120)}`));
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [daemon.phase, devPrompt, query.isPlaceholderData, session]);

  const openTaskSurface = useCallback((surface: TaskSurface) => {
    linkGeneration.current++;
    setInitialFile(undefined);
    setTaskSurface(surface);
    setTaskSurfaceOpen(true);
  }, []);

  const applyModelSelection = useCallback((selection: ModelSelection) => {
    const current = sessionRef.current;
    if (!current) return;
    void runtimeRef.current.updateSessionOptions(current.id, selection).catch((cause) => {
      Alert.alert('Couldn’t change model', cause instanceof Error ? cause.message : String(cause));
    });
  }, []);

  const copyLastResponse = useCallback(async () => {
    const current = sessionRef.current;
    if (!current) return;
    const index = current.messages.findLastIndex((message) => message.role === 'assistant' && message.content.trim());
    const content = assistantResponseFooters(current).get(index)?.content || current.messages[index]?.content;
    if (!content?.trim()) return;
    await Clipboard.setStringAsync(content);
    await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success);
  }, []);

  const confirmDelete = useCallback(() => {
    const current = sessionRef.current;
    if (!current) return;
    Alert.alert(
      `Delete “${displaySessionTitle(current)}”?`,
      'This removes the task and its transcript from the daemon for every device.',
      [
        { text: 'Cancel', style: 'cancel' },
        {
          text: 'Delete',
          style: 'destructive',
          onPress: () => {
            void runtimeRef.current.deleteSession(current.id)
              .then(() => {
                void Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success);
                navigateBack();
              })
              .catch((cause) => {
                Alert.alert('Couldn’t delete task', cause instanceof Error ? cause.message : String(cause));
              });
          },
        },
      ],
    );
  }, []);

  const handleTaskMenuCommand = useCallback(
    (command: string) => {
      if (command === 'review' && !canReview) return;
      if (
        command === 'terminal' ||
        command === 'files' ||
        command === 'review' ||
        command === 'subagents' ||
        command === 'quota'
      ) {
        openTaskSurface(command);
      } else if (command === 'model') {
        setModelSheetOpen(true);
      } else if (command === 'rename') {
        setRenaming(true);
      } else if (command === 'copy-last-response') {
        void copyLastResponse();
      } else if (command === 'reload') {
        void queryRef.current.refetch();
      } else if (command === 'delete') {
        confirmDelete();
      }
    },
    [canReview, confirmDelete, copyLastResponse, openTaskSurface],
  );

  const subtitleParts = [project?.name, daemon.activeProfile?.name].filter(Boolean);
  const title = session ? displaySessionTitle(session) : 'Task';
  // The bar's subtitle doubles as the quiet link indicator, the way messaging
  // apps do it; the banner below only steps in when the outage persists.
  const linkSubtitle = daemon.phase === 'reconnecting'
    ? daemon.outage?.interrupted ? 'Reconnecting…' : 'Connecting…'
    : daemon.phase === 'connecting' || daemon.phase === 'booting'
      ? 'Connecting…'
      : daemon.phase === 'error' ? 'Not connected' : null;
  const subtitle = linkSubtitle ?? (subtitleParts.length ? subtitleParts.join(' · ') : null);
  const hasSession = Boolean(session);
  const transcriptMounted = Boolean(
    session && mountedTranscriptSessionId === session.id,
  );
  const taskMenuActions = useMemo<MenuAction[]>(
    () => [
      ...surfaceCommands.map((item) => ({
        id: item.id,
        title: item.title,
        image: item.symbol,
      })),
      {
        id: 'task-actions',
        title: '',
        displayInline: true,
        subactions: [
          { id: 'model', title: modelLabel, image: modelIcon, imageColor: theme.text },
          ...TASK_MENU_COMMANDS.map((item) => ({
            id: item.id,
            title: item.title,
            image: item.symbol,
            attributes: item.destructive ? { destructive: true } : undefined,
          })),
        ],
      },
    ],
    [modelIcon, modelLabel, surfaceCommands, theme.text],
  );

  // The chrome lives in the native navigation bar, so it stays put while the
  // page slides under a swipe-back. Keyed on the strings, not the session, so
  // streaming updates never touch the bar.
  const headerOptions = useMemo<NativeStackNavigationOptions>(() => {
    const drawer: HeaderActionSpec = {
      icon: { ios: 'sidebar.left', android: 'menu', web: 'menu' },
      label: 'Task history',
      onPress: openTaskDrawer,
    };
    const newTask: HeaderActionSpec = {
      icon: { ios: 'square.and.pencil', android: 'edit_square', web: 'edit' },
      label: 'New task',
      onPress: () => router.dismissTo('/'),
    };
    const nativeItems: NativeStackHeaderItem[] = hasSession
      ? [
          ...nativeHeaderButtons([newTask]),
          {
            type: 'menu',
            label: 'Task options',
            accessibilityLabel: 'Task options',
            icon: { type: 'sfSymbol', name: 'ellipsis' },
            menu: {
              title,
              // These are commands, not a single-selection picker.
              multiselectable: true,
              items: [
                ...surfaceCommands.map((item) => ({
                  type: 'action' as const,
                  label: item.title,
                  icon: { type: 'sfSymbol' as const, name: item.symbol },
                  onPress: () => handleTaskMenuCommand(item.id),
                })),
                {
                  type: 'submenu',
                  label: '',
                  inline: true,
                  multiselectable: true,
                  items: [
                    {
                      type: 'action',
                      label: modelLabel,
                      icon: modelIcon ? { type: 'image', source: modelIcon } : undefined,
                      onPress: () => handleTaskMenuCommand('model'),
                    },
                    ...TASK_MENU_COMMANDS.map((item) => ({
                      type: 'action' as const,
                      label: item.title,
                      icon: { type: 'sfSymbol' as const, name: item.symbol },
                      destructive: item.destructive,
                      onPress: () => handleTaskMenuCommand(item.id),
                    })),
                  ],
                },
              ],
            },
          },
        ]
      : [];
    return {
      headerTitle: Platform.OS === 'ios'
        ? ''
        : () => <HeaderTitle subtitle={subtitle} title={title} />,
      headerTitleAlign: 'left',
      headerRight: hasSession
        ? () => (
            <HeaderActionGroup>
              <HeaderAction {...newTask} />
              <MenuView
                actions={taskMenuActions}
                title={title}
                onPressAction={({ nativeEvent }) =>
                  handleTaskMenuCommand(nativeEvent.event)
                }
              >
                <HeaderMenuTrigger
                  icon={{
                    ios: 'ellipsis',
                    android: 'more_horiz',
                    web: 'more_horiz',
                  }}
                  label="Task options"
                />
              </MenuView>
            </HeaderActionGroup>
          )
        : undefined,
      unstable_headerRightItems: nativeItems.length
        ? () => nativeItems
        : undefined,
      unstable_headerLeftItems: Platform.OS === 'ios'
        ? () => [
            ...nativeHeaderButtons([drawer]),
            {
              type: 'custom' as const,
              element: <HeaderTitle subtitle={subtitle} title={title} />,
              hidesSharedBackground: true,
            },
          ]
        : undefined,
    };
  }, [handleTaskMenuCommand, hasSession, modelIcon, modelLabel, openTaskDrawer, subtitle, surfaceCommands, taskMenuActions, title]);

  return (
    <HostLinkContext.Provider value={links}>
    <KeyboardAvoidingView
      behavior={Platform.OS === 'ios' ? 'padding' : undefined}
      style={[styles.screen, { backgroundColor: theme.background }]}>
      <Stack.Screen options={headerOptions} />
      <View style={styles.body}>
        {session && transcriptMounted ? (
          <ActivitySheetHost key={`activity-sheet:${session.id}`} session={session}>
            <TranscriptList
              headerInset={headerInset}
              hydrated={!query.isPlaceholderData}
              ref={listRef}
              running={running}
              session={session}
              onDevSample={devPrompt ? probe.sample : undefined}
              onUnderHeaderChange={setUnderHeader}
            />
          </ActivitySheetHost>
        ) : (
          <View style={styles.placeholder}>
            <SessionEmpty
              error={query.error}
              loading={Boolean(session) || query.isPending}
              missing={query.data === null}
            />
          </View>
        )}
        <View pointerEvents="box-none" style={[styles.linkBanner, { top: headerInset + 8 }]}>
          <ConnectionBanner floating />
        </View>
        {Boolean(devPrompt && probe.text) && (
          <View pointerEvents="none" style={[styles.devBadge, { top: headerInset + 8 }]}>
            <Text style={styles.devBadgeText}>{probe.text}</Text>
          </View>
        )}
      </View>
      <ScreenHeaderBackdrop visible={underHeader} />
      {session && (
        <MobileComposer
          key={`composer:${daemon.activeProfile?.id}:${session.id}`}
          session={session}
          onSubmitted={() => listRef.current?.followNextGrowth()}
        />
      )}

      {session && (
        <TaskSurfaceSheet
          key={JSON.stringify([daemon.activeProfile?.id, daemon.activeProfile?.address, session.id])}
          initialFile={initialFile}
          onDismiss={() => {
            setTaskSurfaceOpen(false);
          }}
          project={project}
          session={session}
          surface={taskSurface === 'review' && !canReview ? null : taskSurface}
          visible={taskSurfaceOpen}
        />
      )}
      {session && (
        <ModelSheet
          key={`model-sheet:${session.id}`}
          model={session.model ?? null}
          onApply={applyModelSelection}
          onDismiss={() => setModelSheetOpen(false)}
          provider={session.provider}
          visible={modelSheetOpen}
        />
      )}
      {session && (
        <RenameDialog
          initialValue={displaySessionTitle(session)}
          onDismiss={() => setRenaming(false)}
          onSubmit={(title) => runtime.renameSession(session.id, title)}
          visible={renaming}
        />
      )}
    </KeyboardAvoidingView>
    </HostLinkContext.Provider>
  );
}

/**
 * Dev-only motion probe. Screen recorders capture ~8 real fps and cannot
 * tell a seated stream from a bouncing one; the scroll events can. While a
 * stream is followed the native offset must read 0 — `drift` is the largest
 * untouched offset seen in the last second, and `grow` counts content-size
 * commits, so "drift 0" across a fast stream is the pass condition.
 */
function useDevProbe(enabled: boolean) {
  const [status, setStatus] = useState('');
  const [text, setText] = useState('');
  const samples = useRef<TranscriptDevSample[]>([]);
  const rates = useRef<Array<{ at: number; count: number; flips: number }>>([]);
  const growths = useRef(0);
  const lastHeight = useRef(0);

  const sample = useCallback((next: TranscriptDevSample) => {
    if (next.contentHeight !== lastHeight.current) {
      if (lastHeight.current > 0) growths.current += 1;
      lastHeight.current = next.contentHeight;
    }
    samples.current.push(next);
  }, []);

  useEffect(() => {
    if (!enabled) return;
    const timer = setInterval(() => {
      const now = Date.now();
      const recent = samples.current.filter((item) => now - item.at < 1_000);
      samples.current = recent;
      let drift = 0;
      for (const item of recent) {
        if (!item.touching) drift = Math.max(drift, item.offset);
      }
      const latest = recent.at(-1);
      const scrolls = recent.filter((item) => item.source === 'scroll');
      // Direction reversals between consecutive scroll samples: an animation
      // is monotonic, a compensation fight alternates.
      let flips = 0;
      for (let ix = 2; ix < scrolls.length; ix += 1) {
        const a = scrolls[ix - 1]!.offset - scrolls[ix - 2]!.offset;
        const b = scrolls[ix]!.offset - scrolls[ix - 1]!.offset;
        if (a * b < 0) flips += 1;
      }
      // Peaks over the last five seconds survive the snapshot latency of an
      // external reader.
      rates.current = [
        ...rates.current.filter((item) => now - item.at < 5_000),
        { at: now, count: scrolls.length, flips },
      ];
      const peak = Math.max(...rates.current.map((item) => item.count));
      const peakFlips = Math.max(...rates.current.map((item) => item.flips));
      setText(
        `dev: ${status} · scr ${scrolls.length}/s (peak ${peak}, flips ${peakFlips}) · size ${recent.length - scrolls.length}/s · off ${latest ? latest.offset.toFixed(0) : '–'} · drift ${drift.toFixed(0)} · grow ${growths.current} · touch ${latest ? (latest.touching ? 1 : 0) : '–'}`,
      );
    }, 500);
    return () => clearInterval(timer);
  }, [enabled, status]);

  return { sample, setStatus, text: enabled ? text : '' };
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  body: { flex: 1 },
  placeholder: { alignItems: 'center', flex: 1, justifyContent: 'center', paddingHorizontal: 32 },
  linkBanner: { left: 12, position: 'absolute', right: 12, zIndex: 10 },
  devBadge: {
    backgroundColor: 'rgba(0,0,0,0.75)',
    borderRadius: 6,
    left: 12,
    padding: 6,
    position: 'absolute',
  },
  devBadgeText: { color: '#fff', fontSize: 11 },
});
