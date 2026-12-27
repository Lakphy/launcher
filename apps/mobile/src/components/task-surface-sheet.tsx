import {
  BottomSheetFlatList,
  BottomSheetModal,
  BottomSheetSectionList,
  BottomSheetScrollView,
  BottomSheetView,
  type BottomSheetMethods,
} from "@expo/ui/community/bottom-sheet";
import { MenuView, type MenuAction } from "@expo/ui/community/menu";
import { useQuery } from "@tanstack/react-query";
import {
  canStopBackgroundWork,
  firstSubagentPage,
  hostFileOwner,
  hostReadScope,
  resolveHostFile,
  subagentHistoryQuery,
  subagentNavigation,
  supportsSubagentHistory,
  type BackgroundWorkItem,
  type LauncherClient,
  isLiveBackgroundStatus,
  listTerminals,
  TerminalSession,
  type AgentSession,
  type Project,
  type ReviewDiffSource,
  type TerminalInfo,
  type TerminalStatus,
  type TerminalTarget,
  type WorkingTreeEntry,
} from "@launcher/client";
import type { TerminalViewProps, TerminalViewRef } from "expo-libghostty";
import * as Crypto from "expo-crypto";
import {
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type ReactNode,
} from "react";
import {
  ActivityIndicator,
  Alert,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  TextInput,
  View,
  useColorScheme,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

import { GitReviewPanel } from "./git-review-panel";
import { useWorkspaceBranches } from "@/hooks/use-daemon-data";
import { HostLinkContext } from "./host-link";
import { RemotePathPicker } from "./remote-project-picker";
import { HostTextEditor, type FileTarget } from "./host-text-editor";
import { AppSymbol } from "@/components/app-symbol";
import { DiffView } from "@/components/diff-view";
import { liquidGlass } from "@/components/glass-surface";
import { QuotaSurface } from "@/components/quota-surface";
import { MonoFont, NativeTint, Radius } from "@/constants/theme";
import { useTheme } from "@/hooks/use-theme";
import {
  collectWorkspaceDiff,
  daemonKeys,
  listWorkspaceTree,
} from "@/lib/daemon-api";
import { useDaemon } from "@/lib/daemon-context";
import { gitReviewFailure } from "@/lib/git-review";
import { sessionCwd } from "@/lib/mobile-runtime";
import { useRuntime } from "@/lib/runtime-context";
import {
  parseNumstat,
  reviewDiffSourceLabel,
  splitReviewPatch,
  type ReviewPatchFile,
} from "@/lib/task-surfaces";

export type TaskSurface = "terminal" | "files" | "review" | "quota" | "subagents";

type ReviewPatchSection = ReviewPatchFile & { data: ReviewPatchFile[] };

// Loading expo-libghostty registers a native view, even before the terminal
// is opened. Web renders the unavailable message in TerminalSurface instead.
type HostTerminalProps = TerminalViewProps & {
  onHostLink: (event: { nativeEvent: { href: string } }) => void;
};
const TerminalView: ComponentType<HostTerminalProps> = Platform.OS === "web"
  ? () => null
  : require("expo-libghostty").TerminalView;

const SNAP_POINTS = Platform.OS === "ios" ? undefined : ["58%", "100%"];


const SURFACE_DETAILS: Record<
  TaskSurface,
  {
    title: string;
    subtitle: string;
    icon: Parameters<typeof AppSymbol>[0]["name"];
  }
> = {
  subagents: {
    title: "Subagents",
    subtitle: "Delegated work",
    icon: { ios: "person.2", android: "group", web: "group" },
  },
  terminal: {
    title: "Terminal",
    subtitle: "Shell in this task’s workspace",
    icon: { ios: "terminal", android: "terminal", web: "terminal" },
  },
  files: {
    title: "Files",
    subtitle: "Workspace files",
    icon: { ios: "folder", android: "folder", web: "folder" },
  },
  review: {
    title: "Review",
    subtitle: "Workspace changes",
    icon: {
      ios: "doc.text.magnifyingglass",
      android: "difference",
      web: "difference",
    },
  },
  quota: {
    title: "Quota",
    subtitle: "Daemon-tracked account limits",
    icon: {
      ios: "gauge.with.dots.needle.67percent",
      android: "speed",
      web: "speed",
    },
  },
};

export function TaskSurfaceSheet({
  surface,
  visible,
  session,
  project,
  initialFile,
  onDismiss,
}: {
  surface: TaskSurface | null;
  visible: boolean;
  session: AgentSession;
  project: Project | undefined;
  initialFile?: FileTarget;
  onDismiss: () => void;
}) {
  const theme = useTheme();
  const sheet = useRef<BottomSheetMethods>(null);
  const [dirty, setDirty] = useState(false);

  useEffect(() => {
    if (visible && surface) sheet.current?.present();
    else sheet.current?.dismiss();
  }, [surface, visible]);

  return (
    <BottomSheetModal
      ref={sheet}
      backgroundStyle={
        surface === "terminal" || !liquidGlass
          ? { backgroundColor: theme.surface }
          : undefined
      }
      enableDynamicSizing={false}
      enablePanDownToClose={!dirty}
      snapPoints={SNAP_POINTS}
      onDismiss={onDismiss}
    >
      <BottomSheetView style={styles.sheet}>
        {surface && (visible || (surface !== "terminal" && surface !== "subagents" && surface !== "review")) ? (
          <SurfaceBody project={project} session={session} surface={surface}
            initialFile={initialFile} onDirty={setDirty} />
        ) : null}
      </BottomSheetView>
    </BottomSheetModal>
  );
}

function SurfaceBody({
  surface,
  session,
  project,
  initialFile,
  onDirty,
}: {
  initialFile?: FileTarget;
  onDirty: (dirty: boolean) => void;
  surface: TaskSurface;
  session: AgentSession;
  project: Project | undefined;
}) {
  const root = project ? sessionCwd(session, project) : null;
  if (surface === "subagents") {
    return <SubagentSurface key={session.id} sessionId={session.id} />;
  }
  if (surface === "terminal") {
    return <TerminalSurface root={root} />;
  }
  if (surface === "files") {
    return <FilesSurface root={root} initialFile={initialFile} onDirty={onDirty} />;
  }
  if (surface === "quota") {
    return (
      <QuotaSurface
        header={(action, subtitle) => (
          <SurfaceHeader action={action} subtitle={subtitle} surface="quota" />
        )}
        initialProvider={session.provider}
      />
    );
  }
  return <ReviewSurface key={session.id} root={root} />;
}

function SurfaceHeader({
  surface,
  subtitle,
  action,
}: {
  surface: TaskSurface;
  subtitle?: string;
  action?: ReactNode;
}) {
  const theme = useTheme();
  const details = SURFACE_DETAILS[surface];
  return (
    <View style={[styles.header, { borderBottomColor: theme.border }]}>
      <View style={[styles.headerIcon, { backgroundColor: theme.overlay }]}>
        <AppSymbol
          name={details.icon}
          size={15}
          tintColor={theme.textSecondary}
        />
      </View>
      <View style={styles.headerCopy}>
        <Text
          numberOfLines={1}
          style={[styles.headerTitle, { color: theme.text }]}
        >
          {details.title}
        </Text>
        <Text
          numberOfLines={1}
          style={[styles.headerSubtitle, { color: theme.textTertiary }]}
        >
          {subtitle ?? details.subtitle}
        </Text>
      </View>
      {action}
    </View>
  );
}

function SubagentSurface({ sessionId }: { sessionId: string }) {
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const { phase, client, connections, activeProfile } = useDaemon();
  const { subagents, stopSubagent } = useRuntime();
  const agents = subagents[sessionId] ?? [];
  const [history, setHistory] = useState(agents.length === 0);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const selected = agents.find((agent) => agent.key.providerId === selectedId);
  const live = agents.filter((agent) => isLiveBackgroundStatus(agent.status)).length;
  const paddingBottom = Math.max(insets.bottom, 18) + 12;
  const hasHistory = supportsSubagentHistory(client);
  if ((history && hasHistory) || !agents.length) {
    if (!client || phase !== "connected" || !hasHistory) {
      return (
        <PanelMessage
          title="Subagent history"
          detail={phase === "connected" ? "Update the daemon to view history." : "Reconnect to view history."}
        />
      );
    }
    return (
      <SubagentHistory
        key={JSON.stringify([sessionId, activeProfile?.id, connections])}
        sessionId={sessionId}
        client={client}
        scope={[activeProfile?.id ?? "", connections]}
        onOpenRecent={agents.length ? () => setHistory(false) : undefined}
      />
    );
  }
  return (
    <View style={styles.fill}>
      <SurfaceHeader
        surface="subagents"
        subtitle={selected ? selected.title : `${live} active · ${agents.length} total`}
        action={selected && phase === "connected" && canStopBackgroundWork(selected) ? (
          <HeaderTextButton label="Stop" onPress={() => {
            void stopSubagent(sessionId, selected).catch((error) => Alert.alert("Couldn’t stop subagent", errorMessage(error)));
          }} />
        ) : hasHistory && !selected ? (
          <HeaderTextButton label="History" onPress={() => setHistory(true)} />
        ) : null}
      />
      {selected ? (
        <>
          <View style={styles.historyControls}>
            <HeaderTextButton label="‹ All subagents" onPress={() => setSelectedId(null)} />
            {hasHistory ? <HeaderTextButton label="History" onPress={() => setHistory(true)} /> : null}
          </View>
          <BottomSheetScrollView contentContainerStyle={[styles.fileContent, { paddingBottom, gap: 10 }]}>
            <SubagentDetails item={selected} output={selected.output} />
          </BottomSheetScrollView>
        </>
      ) : (
        <BottomSheetFlatList
          data={agents}
          keyExtractor={(item) => item.key.providerId}
          contentContainerStyle={{ paddingBottom }}
          renderItem={({ item }) => (
            <Pressable
              accessibilityRole="button"
              onPress={() => setSelectedId(item.key.providerId)}
              style={({ pressed }) => [styles.header, {
                backgroundColor: pressed ? theme.overlay : theme.surface,
                borderBottomColor: theme.border,
              }]}
            >
              <View style={styles.headerCopy}>
                <Text numberOfLines={2} style={[styles.headerTitle, { color: theme.text }]}>{item.title}</Text>
                {item.role || item.model ? (
                  <Text numberOfLines={1} style={[styles.headerSubtitle, { color: theme.textSecondary }]}>
                    {[item.role, item.model].filter(Boolean).join(" · ")}
                  </Text>
                ) : null}
              </View>
              <Text style={{ color: theme.textSecondary }}>{item.status}</Text>
            </Pressable>
          )}
        />
      )}
    </View>
  );
}

function SubagentDetails({ item, output }: { item: BackgroundWorkItem; output: string | null }) {
  const theme = useTheme();
  return (
    <>
      <Text selectable style={[styles.headerTitle, { color: theme.text }]}>{item.title}</Text>
      <Text style={{ color: theme.textSecondary }}>
        {[item.status, item.role, item.model, new Date(item.startedAtMs).toLocaleString()].filter(Boolean).join(" · ")}
      </Text>
      {item.cwd ? <Text selectable style={{ color: theme.textSecondary }}>{item.cwd}</Text> : null}
      {item.command ? <Text selectable style={{ color: theme.textSecondary }}>{item.command}</Text> : null}
      {item.detail && item.detail !== output ? (
        <Text selectable style={{ color: theme.textSecondary }}>{item.detail}</Text>
      ) : null}
      {item.outputTruncated ? (
        <Text style={{ color: theme.textSecondary }}>Earlier output was truncated</Text>
      ) : null}
      {output ? <Text selectable style={[styles.fileText, { color: theme.text }]}>{output}</Text> : null}
    </>
  );
}

function SubagentHistory({ client, sessionId, scope, onOpenRecent }: {
  client: LauncherClient;
  sessionId: string;
  scope: [string, number];
  onOpenRecent?: () => void;
}) {
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const paddingBottom = Math.max(insets.bottom, 18) + 12;
  const [page, setPage] = useState(firstSubagentPage);
  const query = useQuery(subagentHistoryQuery(client, scope, sessionId, page));
  const data = query.data;
  const { number, previous, next, list } = subagentNavigation(page, data);
  const item = page.record?.item;
  return (
    <View style={styles.fill}>
      <SurfaceHeader
        surface="subagents"
        subtitle={page.record ? `#${page.record.id} · ${page.record.item.title}` : "History"}
        action={!query.isFetching ? (
          <HeaderTextButton label={query.isError ? "Retry" : "Refresh"} onPress={() => void query.refetch()} />
        ) : null}
      />
      {item || onOpenRecent ? (
        <View style={styles.historyControls}>
          {item ? <HeaderTextButton label="‹ History" onPress={() => setPage(list)} /> : null}
          {onOpenRecent ? <HeaderTextButton label="Recent" onPress={onOpenRecent} /> : null}
        </View>
      ) : null}
      {previous || next ? (
        <View style={styles.historyControls}>
          {previous ? (
            <HeaderTextButton label={item ? "‹ Previous page" : "‹ Newer"} onPress={() => setPage(previous)} />
          ) : null}
          <Text style={{ color: theme.textSecondary }}>Page {number}</Text>
          {next ? <HeaderTextButton label={item ? "Next page ›" : "Older ›"} onPress={() => setPage(next)} /> : null}
        </View>
      ) : null}
      {query.isError ? <PanelMessage title="Couldn’t load history" detail={errorMessage(query.error)} />
        : query.isPending ? <LoadingMessage />
        : item && data?.type === "subagentOutput" ? (
          <BottomSheetScrollView key={number} contentContainerStyle={[styles.fileContent, { paddingBottom, gap: 10 }]}>
            <SubagentDetails item={item} output={data.text} />
            {!data.totalBytes ? <Text style={{ color: theme.textSecondary }}>No output yet</Text> : null}
          </BottomSheetScrollView>
        ) : data?.type === "subagentHistory" && data.entries.length ? (
          <BottomSheetFlatList
            key={number}
            data={data.entries}
            keyExtractor={(record) => String(record.id)}
            contentContainerStyle={{ paddingBottom }}
            renderItem={({ item: record }) => (
              <Pressable
                accessibilityRole="button"
                onPress={() => setPage({ ...list, record })}
                style={({ pressed }) => [styles.header, {
                  backgroundColor: pressed ? theme.overlay : theme.surface,
                  borderBottomColor: theme.border,
                }]}
              >
                <View style={styles.headerCopy}>
                  <Text numberOfLines={2} style={[styles.headerTitle, { color: theme.text }]}>{record.item.title}</Text>
                  <Text numberOfLines={2} style={[styles.headerSubtitle, { color: theme.textSecondary }]}>
                    #{record.id} · {[record.item.role, record.item.model, new Date(record.item.startedAtMs).toLocaleString()].filter(Boolean).join(" · ")}
                  </Text>
                </View>
                <Text style={{ color: theme.textSecondary }}>{record.item.status}</Text>
              </Pressable>
            )}
          />
        ) : <PanelMessage title="No subagent history" detail="Saved subagent tasks will appear here." />}
    </View>
  );
}

function TerminalSurface({ root }: { root: string | null }) {
  const theme = useTheme();

  if (!root) {
    return (
      <View style={[styles.fill, { backgroundColor: theme.surface }]}>
        <PanelMessage
          detail="This task does not have an available workspace."
          title="No workspace"
        />
      </View>
    );
  }
  if (Platform.OS === "web") {
    return (
      <View style={[styles.fill, { backgroundColor: theme.surface }]}>
        <PanelMessage
          detail="The native terminal is available on iOS and Android."
          title="Unavailable on web"
        />
      </View>
    );
  }

  return (
    <View style={[styles.fill, { backgroundColor: theme.surface }]}>
      <TerminalPicker key={root} root={root} />
    </View>
  );
}

function newTerminal(cwd: string): TerminalTarget {
  return { cwd, terminalId: Crypto.randomUUID(), runtimeId: Crypto.randomUUID() };
}

function TerminalPicker({ root }: { root: string }) {
  const { client, phase } = useDaemon();
  const theme = useTheme();
  const [target, setTarget] = useState<TerminalTarget>();
  const [shells, setShells] = useState<TerminalInfo[]>();
  const [error, setError] = useState<string>();

  useEffect(() => {
    if (target || !client || phase !== "connected") return;
    let active = true;
    setError(undefined);
    void listTerminals(client, root).then((items) => {
      if (!active) return;
      if (items.length) setShells(items);
      else setTarget(newTerminal(root));
    }).catch((cause) => {
      if (active) setError(errorMessage(cause));
    });
    return () => { active = false };
  }, [client, phase, root, target]);

  if (target && client) {
    return (
      <TerminalConsole
        key={`${hostFileOwner(client)}:${target.terminalId}`}
        client={client}
        target={target}
      />
    );
  }
  if (phase !== "connected" || (!shells && !error)) return <LoadingMessage />;
  return (
    <View style={styles.fill}>
      <SurfaceHeader
        surface="terminal"
        subtitle="Workspace terminals"
        action={<HeaderTextButton label="New terminal" onPress={() => setTarget(newTerminal(root))} />}
      />
      {error ? <PanelMessage title="Couldn’t list terminals" detail={error} /> : (
        <BottomSheetScrollView>
          {shells?.map((item) => (
            <Pressable
              key={item.terminalId}
              accessibilityRole="button"
              onPress={() => setTarget({ ...item, existing: true })}
              style={({ pressed }) => [styles.header, {
                backgroundColor: pressed ? theme.overlay : theme.surface,
                borderBottomColor: theme.border,
              }]}
            >
              <Text style={[styles.headerTitle, { color: theme.text }]}>
                {item.terminalId.slice(0, 8)} · {item.cols}×{item.rows}
              </Text>
              <Text style={{ color: theme.textSecondary }}>
                {item.exited ? "Shell exited" : item.hasWriter ? "Read only" : "Resume"}
              </Text>
            </Pressable>
          ))}
        </BottomSheetScrollView>
      )}
    </View>
  );
}

function TerminalConsole({
  client,
  target,
}: {
  client: LauncherClient;
  target: TerminalTarget;
}) {
  const theme = useTheme();
  const colorScheme = useColorScheme();
  const terminal = useRef<TerminalViewRef>(null);
  const links = useContext(HostLinkContext);
  const [link, setLink] = useState<string | null>(null);
  // The explicit field also supports plain paths that the emulator did
  // not recognize as links. It never reads the device clipboard itself.
  const openLink = () => {
    if (link?.trim()) links.open(link, target.cwd);
    setLink(null);
  };
  const size = useRef({ cols: 80, rows: 24 });
  const [status, setStatus] = useState<TerminalStatus>();

  const session = useMemo(() => new TerminalSession(target, {
    output: (data) => terminal.current!.write(data),
    reset: () => terminal.current!.writeText("\x18\x1bc\x1b[3J"),
    // Preserve the final screen. Ghostty's finish(0) treats a missing
    // runtime as a failed launch and writes its own message into the grid.
    changed: setStatus,
  }), [target]);

  useEffect(() => {
    if (!client) return;
    session.resize(size.current.cols, size.current.rows);
    return session.start(client);
  }, [client, session]);

  const report = (cause: unknown) => Alert.alert("Terminal", errorMessage(cause));
  const message = status?.error ?? (
    status?.phase === "ready"
      ? status.writable ? target.terminalId.slice(0, 8) : "Read only"
      : status?.phase === "exited" ? "Shell exited"
        : status?.phase === "disconnected" ? "Reconnecting…"
          : status?.phase === "replaying" ? "Restoring terminal…" : "Starting terminal…"
  );

  return (
    <View style={styles.terminalBody}>
      {link !== null ? (
        <View style={[styles.terminalBar, { borderBottomColor: theme.border }]}>
          <TextInput autoFocus autoCapitalize="none" autoCorrect={false}
            accessibilityLabel="Terminal file path or URL" placeholder="Paste a file path or URL"
            placeholderTextColor={theme.textTertiary} style={[styles.fill, { color: theme.text }]}
            value={link} onChangeText={setLink} onSubmitEditing={openLink} />
          <HeaderTextButton label="Open" onPress={openLink} />
          <HeaderTextButton label="Cancel" onPress={() => setLink(null)} />
        </View>
      ) : (
        <View style={[styles.terminalBar, { borderBottomColor: theme.border }]}>
          <Text style={[styles.terminalStatusText, { color: theme.textSecondary }]}>{message}</Text>
          <HeaderTextButton label="Open link" onPress={() => setLink("")} />
          {status?.phase === "error" && status.resumable ? (
            <HeaderTextButton label="Retry" onPress={() => session.retry()} />
          ) : null}
          {status?.phase === "ready" && status.resumable && (status.writable ? (
            <MenuView
              actions={[
                { id: "keep", title: "Keep alive", state: status.keepAlive ? "on" : "off" },
                { id: "end", title: "End shell", attributes: { destructive: true } },
              ]}
              onPressAction={({ nativeEvent }) => {
                if (nativeEvent.event === "keep") {
                  void session.setKeepAlive(!status.keepAlive).catch(report);
                } else if (nativeEvent.event === "end") {
                  Alert.alert("End shell?", "Running commands will stop on all devices.", [
                    { text: "Cancel", style: "cancel" },
                    { text: "End shell", style: "destructive", onPress: () => {
                      void session.terminate().catch(report);
                    } },
                  ]);
                }
              }}
            >
              <View accessible accessibilityRole="button" style={styles.textButton}>
                <Text style={[styles.textButtonLabel, { color: NativeTint }]}>Options</Text>
              </View>
            </MenuView>
          ) : (
            <HeaderTextButton label="Take control" onPress={() => session.takeControl()} />
          ))}
        </View>
      )}
      {status?.gap ? (
        <Text style={[styles.terminalWarning, { color: theme.text }]}>
          Some earlier output expired. The screen may be incomplete.
        </Text>
      ) : null}
      <TerminalView
        ref={terminal}
        fontSize={12}
        style={styles.fill}
        theme={{
          background: theme.surface,
          foreground: theme.text,
          cursorColor: theme.text,
          selectionBackground: colorScheme === "dark" ? "#40546f" : "#c8d8ee",
        }}
        onHostLink={({ nativeEvent }) => {
          const text = nativeEvent.href.trim();
          if (text && !/[\r\n\0]/.test(text)) links.open(text, target.cwd);
        }}
        onInput={({ nativeEvent }) => session.write(nativeEvent.data)}
        onResize={({ nativeEvent }) => {
          size.current = { cols: nativeEvent.cols, rows: nativeEvent.rows };
          session.resize(nativeEvent.cols, nativeEvent.rows);
        }}
      />
    </View>
  );
}

function FilesSurface({ root, initialFile, onDirty }: {
  root: string | null;
  initialFile?: FileTarget;
  onDirty: (dirty: boolean) => void;
}) {
  const daemon = useDaemon();
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const profileId = daemon.activeProfile?.id ?? "disconnected";
  const [expanded, setExpanded] = useState<string[]>([]);
  const [selected, setSelected] = useState<FileTarget>();
  const [picking, setPicking] = useState(false);
  const dirtyRoot = useRef<string | null>(null);
  const navigation = useRef(0);
  const editorRoot = dirtyRoot.current ?? root;
  useEffect(() => {
    navigation.current++;
    if (dirtyRoot.current === null) {
      setSelected(initialFile?.directory ? undefined : initialFile);
      setPicking(Boolean(initialFile?.directory));
      setExpanded([]);
      onDirty(false);
    }
    return () => { navigation.current++; };
  }, [initialFile, root, onDirty]);

  const tree = useQuery({
    queryKey: [...daemonKeys.workspaceTree(profileId, root ?? "none", expanded), ...hostReadScope(daemon.client)],
    queryFn: () => listWorkspaceTree(daemon.client!, root!, expanded),
    enabled: Boolean(daemon.client && daemon.phase === "connected" && root && !selected),
  });
  // A late picker reply must never replace a file subsequently opened in
  // the tree. Keep a dirty buffer bound to its original checkout.
  if (selected && editorRoot) {
    return (
      <HostTextEditor key={JSON.stringify([editorRoot, selected.path])}
        root={editorRoot} moved={editorRoot !== root} target={selected}
        onDirty={(dirty) => {
          dirtyRoot.current = dirty ? editorRoot : null;
          onDirty(dirty);
        }}
        onBack={() => {
          navigation.current++;
          dirtyRoot.current = null;
          onDirty(false);
          setSelected(undefined);
        }} />
    );
  }
  if (!root) {
    return (
      <View style={styles.fill}>
        <SurfaceHeader surface="files" />
        <PanelMessage
          detail="This task does not have an available workspace."
          title="No workspace"
        />
      </View>
    );
  }

  return (
    <View style={styles.fill}>
      <RemotePathPicker visible={picking} mode="file" workspacePath={initialFile?.directory ?? root}
        onDismiss={() => setPicking(false)}
        onSelect={(path) => {
          const client = daemon.client;
          if (!client) return;
          const request = ++navigation.current;
          const generation = client.generation;
          const current = () => request === navigation.current && client.connected && client.generation === generation;
          void resolveHostFile(client, root, { kind: "file", path }).then((file) => {
            if (current() && !file.is_dir) setSelected({ path: file.relative_path });
          }).catch((error) => {
            if (current()) Alert.alert("Cannot open file", errorMessage(error));
          });
        }} />
      <SurfaceHeader
        action={
          <View style={{ flexDirection: "row", gap: 12 }}>
            <HeaderTextButton label="Open…" onPress={() => { navigation.current++; setPicking(true); }} />
            <HeaderTextButton label="Refresh" onPress={() => void tree.refetch()} />
          </View>
        }
        surface="files"
      />
      {tree.isPending ? (
        <LoadingMessage />
      ) : tree.error ? (
        <PanelMessage
          detail={errorMessage(tree.error)}
          title="Couldn’t load files"
        />
      ) : (
        <BottomSheetFlatList<WorkingTreeEntry>
          contentContainerStyle={{
            paddingBottom: Math.max(insets.bottom, 18) + 12,
          }}
          data={tree.data ?? []}
          keyExtractor={(entry) => entry.relativePath}
          keyboardShouldPersistTaps="handled"
          ListEmptyComponent={
            <PanelMessage
              detail="The workspace has no visible files."
              title="No files"
            />
          }
          renderItem={({ item }) => (
            <Pressable
              accessibilityHint={
                item.isDir
                  ? item.expanded
                    ? "Collapses folder"
                    : "Expands folder"
                  : "Opens file"
              }
              accessibilityRole="button"
              accessibilityState={{
                expanded: item.isDir ? item.expanded : undefined,
              }}
              onPress={() => {
                navigation.current++;
                if (!item.isDir) {
                  setSelected({ path: item.relativePath });
                  return;
                }
                setExpanded((current) =>
                  current.includes(item.absolutePath)
                    ? current.filter((path) => path !== item.absolutePath)
                    : [...current, item.absolutePath].sort(),
                );
              }}
              style={({ pressed }) => [
                styles.fileRow,
                {
                  backgroundColor: pressed
                    ? theme.overlayStrong
                    : "transparent",
                  paddingLeft: 14 + Math.min(item.depth, 12) * 16,
                },
              ]}
            >
              <AppSymbol
                name={
                  item.isDir
                    ? {
                        ios: item.expanded ? "chevron.down" : "chevron.right",
                        android: item.expanded
                          ? "expand_more"
                          : "chevron_right",
                        web: item.expanded ? "expand_more" : "chevron_right",
                      }
                    : { ios: "doc", android: "draft", web: "draft" }
                }
                size={item.isDir ? 12 : 14}
                tintColor={theme.textTertiary}
              />
              <Text
                numberOfLines={1}
                style={[styles.fileRowLabel, { color: theme.text }]}
              >
                {item.name}
              </Text>
            </Pressable>
          )}
        />
      )}
    </View>
  );
}

const REVIEW_SOURCES: ReviewDiffSource[] = [
  "uncommitted",
  "unstaged",
  "staged",
  "committed",
  "branch",
];

function ReviewSurface({ root }: { root: string | null }) {
  const daemon = useDaemon();
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const profileId = daemon.activeProfile?.id ?? "disconnected";
  const [source, setSource] = useState<ReviewDiffSource>("uncommitted");
  const [manage, setManage] = useState(false);
  const branches = useWorkspaceBranches(root);
  const repository = branches.data?.repository;
  const scope = hostReadScope(daemon.client);
  const writable = daemon.phase === "connected" && !branches.isError && !branches.isPlaceholderData;

  const diff = useQuery({
    queryKey: [...daemonKeys.workspaceDiff(profileId, root ?? "none", source), ...scope],
    queryFn: () => collectWorkspaceDiff(daemon.client!, root!, source),
    enabled: Boolean(daemon.client && daemon.phase === "connected" && root),
  });
  const files = useMemo(
    () => splitReviewPatch(diff.data?.patch ?? ""),
    [diff.data?.patch],
  );
  const sections = useMemo<ReviewPatchSection[]>(
    () => files.map((file) => ({ ...file, data: [file] })),
    [files],
  );
  const stats = useMemo(
    () => parseNumstat(diff.data?.numstat ?? ""),
    [diff.data?.numstat],
  );
  const actions = useMemo<MenuAction[]>(
    () => REVIEW_SOURCES.map((item) => ({
      id: item,
      title: reviewDiffSourceLabel(item),
      state: source === item ? ("on" as const) : ("off" as const),
    })),
    [source],
  );

  if (!root) {
    return (
      <View style={styles.fill}>
        <SurfaceHeader surface="review" />
        <PanelMessage
          detail="This task does not have an available workspace."
          title="No workspace"
        />
      </View>
    );
  }

  if (manage && writable && daemon.client && repository) {
    return <GitReviewPanel key={JSON.stringify([profileId, root, repository, ...scope])}
      client={daemon.client} profileId={profileId} cwd={root} repository={repository}
      close={() => setManage(false)} />;
  }

  return (
    <View style={styles.fill}>
      <SurfaceHeader
        action={
          <View style={{ flexDirection: "row", gap: 12 }}>
            {writable && repository && <HeaderTextButton label="Git…" onPress={() => setManage(true)} />}
            <HeaderTextButton label="Refresh" onPress={() => { void branches.refetch(); void diff.refetch(); }} />
          </View>
        }
        subtitle={reviewDiffSourceLabel(source)}
        surface="review"
      />
      <View
        style={[styles.reviewControls, { borderBottomColor: theme.border }]}
      >
        <MenuView
          actions={actions}
          onPressAction={({ nativeEvent }) => {
            const item = REVIEW_SOURCES.find((choice) => choice === nativeEvent.event);
            if (item) setSource(item);
          }}
        >
          <View
            accessible
            accessibilityLabel="Choose review source"
            accessibilityRole="button"
            style={[styles.sourceButton, { backgroundColor: theme.overlay }]}
          >
            <Text style={[styles.sourceLabel, { color: theme.text }]}>
              {reviewDiffSourceLabel(source)}
            </Text>
            <AppSymbol
              name={{
                ios: "chevron.up.chevron.down",
                android: "unfold_more",
                web: "unfold_more",
              }}
              size={12}
              tintColor={theme.textTertiary}
            />
          </View>
        </MenuView>
        <Text style={styles.reviewStats}>
          <Text style={{ color: theme.textTertiary }}>
            {stats.files} {stats.files === 1 ? "file" : "files"}{" "}
          </Text>
          <Text style={{ color: theme.success }}>+{stats.additions}</Text>
          <Text style={{ color: theme.textGhost }}> </Text>
          <Text style={{ color: theme.danger }}>−{stats.deletions}</Text>
        </Text>
      </View>
      {branches.isError && (
        <Text accessibilityLiveRegion="polite" style={[styles.contextNote, { color: theme.danger }]}>
          Git actions unavailable. {gitReviewFailure(branches.error)}
        </Text>
      )}
      {diff.isPending ? (
        <LoadingMessage />
      ) : diff.error ? (
        <PanelMessage
          detail={gitReviewFailure(diff.error)}
          title="Couldn’t load review"
        />
      ) : (
        <BottomSheetSectionList<ReviewPatchFile, ReviewPatchSection>
          contentContainerStyle={[
            styles.reviewList,
            { paddingBottom: Math.max(insets.bottom, 18) + 12 },
          ]}
          sections={sections}
          keyExtractor={(file) => file.key}
          stickySectionHeadersEnabled
          ListHeaderComponent={
            !diff.data?.completeContext ? (
              <Text
                style={[
                  styles.contextNote,
                  { color: theme.warning, backgroundColor: theme.warningSoft },
                ]}
              >
                This comparison has partial context.
              </Text>
            ) : undefined
          }
          ListEmptyComponent={
            <PanelMessage
              detail="There are no changes in this comparison."
              title="No changes"
            />
          }
          renderSectionHeader={({ section }) => (
            <View
              style={[
                styles.diffFileHeader,
                {
                  backgroundColor: theme.surface,
                  borderBottomColor: theme.border,
                },
              ]}
            >
              <AppSymbol
                name={{ ios: "doc", android: "draft", web: "draft" }}
                size={13}
                tintColor={theme.textTertiary}
              />
              <Text
                numberOfLines={1}
                style={[styles.diffPath, { color: theme.textSecondary }]}
              >
                {section.path}
              </Text>
            </View>
          )}
          renderItem={({ item }) => (
            <View
              style={[
                styles.diffSection,
                { borderBottomColor: theme.border },
              ]}
            >
              <DiffView diff={item.patch} mode="review" />
            </View>
          )}
        />
      )}
    </View>
  );
}

function HeaderTextButton({
  label,
  onPress,
}: {
  label: string;
  onPress: () => void;
}) {
  return (
    <Pressable
      accessibilityRole="button"
      hitSlop={6}
      onPress={onPress}
      style={({ pressed }) => [
        styles.textButton,
        { opacity: pressed ? 0.5 : 1 },
      ]}
    >
      <Text style={[styles.textButtonLabel, { color: NativeTint }]}>
        {label}
      </Text>
    </Pressable>
  );
}

function LoadingMessage() {
  const theme = useTheme();
  return (
    <View accessibilityLabel="Loading" style={styles.loading}>
      <ActivityIndicator color={NativeTint} />
      <Text style={[styles.loadingText, { color: theme.textTertiary }]}>
        Loading…
      </Text>
    </View>
  );
}

function PanelMessage({ title, detail }: { title: string; detail: string }) {
  const theme = useTheme();
  return (
    <View style={styles.message}>
      <Text style={[styles.messageTitle, { color: theme.text }]}>{title}</Text>
      <Text style={[styles.messageDetail, { color: theme.textTertiary }]}>
        {detail}
      </Text>
    </View>
  );
}

function errorMessage(cause: unknown): string {
  return cause instanceof Error ? cause.message : String(cause);
}

const styles = StyleSheet.create({
  sheet: { flex: 1, minHeight: 0 },
  fill: { flex: 1, minHeight: 0 },
  header: {
    alignItems: "center",
    borderBottomWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    gap: 10,
    minHeight: 54,
    paddingHorizontal: 14,
    paddingVertical: 8,
  },
  headerIcon: {
    alignItems: "center",
    borderRadius: Radius.small,
    height: 30,
    justifyContent: "center",
    width: 30,
  },
  headerCopy: { flex: 1, minWidth: 0 },
  historyControls: {
    flexDirection: "row",
    flexWrap: "wrap",
    justifyContent: "space-between",
    alignItems: "center",
    paddingHorizontal: 10,
    gap: 8,
  },
  headerTitle: { fontSize: 15, fontWeight: "600" },
  headerSubtitle: { fontSize: 11.5, marginTop: 1 },
  textButton: { justifyContent: "center", minHeight: 36, paddingHorizontal: 4 },
  textButtonLabel: { fontSize: 14, fontWeight: "500" },
  terminalBody: { flex: 1, minHeight: 0, position: "relative" },
  terminalBar: {
    alignItems: "center",
    borderBottomWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    minHeight: 40,
    paddingHorizontal: 14,
  },
  terminalStatusText: { flex: 1, fontSize: 13 },
  terminalWarning: { paddingHorizontal: 14, paddingVertical: 6, fontSize: 13 },
  backRow: {
    alignItems: "center",
    flexDirection: "row",
    gap: 5,
    minHeight: 38,
    paddingHorizontal: 15,
  },
  backLabel: { fontSize: 14.5, fontWeight: "500" },
  fileContent: { paddingHorizontal: 14, paddingTop: 4 },
  fileText: { fontFamily: MonoFont, fontSize: 11.5, lineHeight: 17 },
  truncated: { fontSize: 11, marginTop: 14 },
  fileRow: {
    alignItems: "center",
    flexDirection: "row",
    gap: 8,
    minHeight: 39,
    paddingRight: 14,
  },
  fileRowLabel: { flex: 1, fontSize: 13.5 },
  reviewControls: {
    alignItems: "center",
    borderBottomWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    justifyContent: "space-between",
    minHeight: 48,
    paddingHorizontal: 14,
  },
  sourceButton: {
    alignItems: "center",
    borderRadius: Radius.small,
    flexDirection: "row",
    gap: 8,
    minHeight: 32,
    paddingHorizontal: 10,
  },
  sourceLabel: { fontSize: 13, fontWeight: "500" },
  reviewStats: { fontSize: 11.5 },
  reviewList: { paddingTop: 0 },
  contextNote: {
    borderRadius: Radius.small,
    fontSize: 11.5,
    margin: 12,
    padding: 9,
  },
  diffSection: {
    borderBottomWidth: StyleSheet.hairlineWidth,
    overflow: "hidden",
  },
  diffFileHeader: {
    alignItems: "center",
    borderBottomWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    gap: 8,
    minHeight: 36,
    paddingHorizontal: 12,
  },
  diffPath: { flex: 1, fontSize: 12.5, fontWeight: "500" },
  loading: {
    alignItems: "center",
    flex: 1,
    gap: 10,
    justifyContent: "center",
    padding: 24,
  },
  loadingText: { fontSize: 12.5 },
  message: {
    alignItems: "center",
    flex: 1,
    justifyContent: "center",
    padding: 28,
  },
  messageTitle: { fontSize: 15, fontWeight: "600", textAlign: "center" },
  messageDetail: {
    fontSize: 12.5,
    lineHeight: 18,
    marginTop: 5,
    textAlign: "center",
  },
});
