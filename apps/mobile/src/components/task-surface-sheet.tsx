import {
  BottomSheetFlatList,
  BottomSheetModal,
  BottomSheetSectionList,
  BottomSheetScrollView,
  BottomSheetView,
  type BottomSheetMethods,
} from "@expo/ui/community/bottom-sheet";
import { MenuView, type MenuAction } from "@expo/ui/community/menu";
import { keepPreviousData, useQuery } from "@tanstack/react-query";
import {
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
import { TerminalView, type TerminalViewRef } from "expo-libghostty";
import * as Crypto from "expo-crypto";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from "react";
import {
  ActivityIndicator,
  Alert,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  View,
  useColorScheme,
} from "react-native";
import { useSafeAreaInsets } from "react-native-safe-area-context";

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
  readWorkspaceTextFile,
} from "@/lib/daemon-api";
import { useDaemon } from "@/lib/daemon-context";
import { sessionCwd } from "@/lib/mobile-runtime";
import {
  latestReviewTurnSource,
  parseNumstat,
  reviewDiffSourceLabel,
  splitReviewPatch,
  type ReviewPatchFile,
} from "@/lib/task-surfaces";

export type TaskSurface = "terminal" | "files" | "review" | "quota";

type ReviewPatchSection = ReviewPatchFile & { data: ReviewPatchFile[] };

const SNAP_POINTS = Platform.OS === "ios" ? undefined : ["58%", "100%"];
const MAX_FILE_CHARACTERS = 250_000;

const SURFACE_DETAILS: Record<
  TaskSurface,
  {
    title: string;
    subtitle: string;
    icon: Parameters<typeof AppSymbol>[0]["name"];
  }
> = {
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
  onDismiss,
}: {
  surface: TaskSurface | null;
  visible: boolean;
  session: AgentSession;
  project: Project | undefined;
  onDismiss: () => void;
}) {
  const theme = useTheme();
  const sheet = useRef<BottomSheetMethods>(null);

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
      enablePanDownToClose
      snapPoints={SNAP_POINTS}
      onDismiss={onDismiss}
    >
      <BottomSheetView style={styles.sheet}>
        {surface && (surface !== "terminal" || visible) ? (
          <SurfaceBody project={project} session={session} surface={surface} />
        ) : null}
      </BottomSheetView>
    </BottomSheetModal>
  );
}

function SurfaceBody({
  surface,
  session,
  project,
}: {
  surface: TaskSurface;
  session: AgentSession;
  project: Project | undefined;
}) {
  const root = project ? sessionCwd(session, project) : null;
  if (surface === "terminal") {
    return <TerminalSurface root={root} />;
  }
  if (surface === "files") {
    return <FilesSurface root={root} />;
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
  return <ReviewSurface root={root} session={session} />;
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

  if (target) return <TerminalConsole target={target} />;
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

function TerminalConsole({ target }: { target: TerminalTarget }) {
  const { client } = useDaemon();
  const theme = useTheme();
  const colorScheme = useColorScheme();
  const terminal = useRef<TerminalViewRef>(null);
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
      {status?.phase !== "ready" || status.resumable ? (
        <View style={[styles.terminalBar, { borderBottomColor: theme.border }]}>
          <Text style={[styles.terminalStatusText, { color: theme.textSecondary }]}>{message}</Text>
          {status?.phase === "error" && status.resumable ? (
            <HeaderTextButton label="Retry" onPress={() => session.retry()} />
          ) : null}
          {status?.phase === "ready" && (status.writable ? (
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
      ) : null}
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
        onInput={({ nativeEvent }) => session.write(nativeEvent.data)}
        onResize={({ nativeEvent }) => {
          size.current = { cols: nativeEvent.cols, rows: nativeEvent.rows };
          session.resize(nativeEvent.cols, nativeEvent.rows);
        }}
      />
    </View>
  );
}

function FilesSurface({ root }: { root: string | null }) {
  const daemon = useDaemon();
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const profileId = daemon.activeProfile?.id ?? "disconnected";
  const [expanded, setExpanded] = useState<string[]>([]);
  const [selectedPath, setSelectedPath] = useState<string | null>(null);

  useEffect(() => {
    setExpanded([]);
    setSelectedPath(null);
  }, [root]);

  const tree = useQuery({
    queryKey: daemonKeys.workspaceTree(profileId, root ?? "none", expanded),
    queryFn: () => listWorkspaceTree(daemon.client!, root!, expanded),
    enabled: Boolean(daemon.client && daemon.phase === "connected" && root),
    placeholderData: keepPreviousData,
  });
  const file = useQuery({
    queryKey: daemonKeys.workspaceFile(
      profileId,
      root ?? "none",
      selectedPath ?? "none",
    ),
    queryFn: () => readWorkspaceTextFile(daemon.client!, root!, selectedPath!),
    enabled: Boolean(
      daemon.client && daemon.phase === "connected" && root && selectedPath,
    ),
  });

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

  if (selectedPath) {
    const truncated = (file.data?.length ?? 0) > MAX_FILE_CHARACTERS;
    return (
      <View style={styles.fill}>
        <SurfaceHeader
          action={
            <HeaderTextButton
              label="Refresh"
              onPress={() => void file.refetch()}
            />
          }
          subtitle={selectedPath}
          surface="files"
        />
        <Pressable
          accessibilityHint="Returns to the workspace file list"
          accessibilityRole="button"
          onPress={() => setSelectedPath(null)}
          style={({ pressed }) => [
            styles.backRow,
            { opacity: pressed ? 0.55 : 1 },
          ]}
        >
          <AppSymbol
            name={{
              ios: "chevron.left",
              android: "arrow_back",
              web: "arrow_back",
            }}
            size={13}
            tintColor={NativeTint}
          />
          <Text style={[styles.backLabel, { color: NativeTint }]}>Files</Text>
        </Pressable>
        {file.isPending ? (
          <LoadingMessage />
        ) : file.error ? (
          <PanelMessage
            detail={errorMessage(file.error)}
            title="Couldn’t read file"
          />
        ) : (
          <BottomSheetScrollView
            contentContainerStyle={[
              styles.fileContent,
              { paddingBottom: Math.max(insets.bottom, 18) + 12 },
            ]}
            horizontal={false}
            showsVerticalScrollIndicator
          >
            <Text selectable style={[styles.fileText, { color: theme.text }]}>
              {(file.data ?? "").slice(0, MAX_FILE_CHARACTERS)}
            </Text>
            {truncated ? (
              <Text style={[styles.truncated, { color: theme.textTertiary }]}>
                File truncated in this viewer.
              </Text>
            ) : null}
          </BottomSheetScrollView>
        )}
      </View>
    );
  }

  return (
    <View style={styles.fill}>
      <SurfaceHeader
        action={
          <HeaderTextButton
            label="Refresh"
            onPress={() => void tree.refetch()}
          />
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
                if (!item.isDir) {
                  setSelectedPath(item.relativePath);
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

const STANDARD_REVIEW_SOURCES: Array<{
  id: Exclude<ReviewDiffSource, object>;
  source: Exclude<ReviewDiffSource, object>;
}> = [
  { id: "uncommitted", source: "uncommitted" },
  { id: "unstaged", source: "unstaged" },
  { id: "staged", source: "staged" },
  { id: "committed", source: "committed" },
  { id: "branch", source: "branch" },
];

function ReviewSurface({
  root,
  session,
}: {
  root: string | null;
  session: AgentSession;
}) {
  const daemon = useDaemon();
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const profileId = daemon.activeProfile?.id ?? "disconnected";
  const lastTurn = useMemo(() => latestReviewTurnSource(session), [session]);
  const [source, setSource] = useState<ReviewDiffSource>("uncommitted");

  useEffect(() => setSource("uncommitted"), [session.id]);

  const diff = useQuery({
    queryKey: daemonKeys.workspaceDiff(profileId, root ?? "none", source),
    queryFn: () => collectWorkspaceDiff(daemon.client!, root!, source),
    enabled: Boolean(daemon.client && daemon.phase === "connected" && root),
    placeholderData: keepPreviousData,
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
    () => [
      ...(lastTurn
        ? [
            {
              id: "last-turn",
              title: reviewDiffSourceLabel(lastTurn),
              image: "clock.arrow.circlepath" as const,
              state:
                typeof source === "object" ? ("on" as const) : ("off" as const),
            },
          ]
        : []),
      ...STANDARD_REVIEW_SOURCES.map((item) => ({
        id: item.id,
        title: reviewDiffSourceLabel(item.source),
        state: source === item.source ? ("on" as const) : ("off" as const),
      })),
    ],
    [lastTurn, source],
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

  return (
    <View style={styles.fill}>
      <SurfaceHeader
        action={
          <HeaderTextButton
            label="Refresh"
            onPress={() => void diff.refetch()}
          />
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
            if (nativeEvent.event === "last-turn" && lastTurn) {
              setSource(lastTurn);
              return;
            }
            const item = STANDARD_REVIEW_SOURCES.find(
              (choice) => choice.id === nativeEvent.event,
            );
            if (item) setSource(item.source);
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
      {diff.isPending ? (
        <LoadingMessage />
      ) : diff.error ? (
        <PanelMessage
          detail={errorMessage(diff.error)}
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
            ) : null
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
