import { ComputerUseControls } from '@/components/computer-use-controls';
import { usePathComposer } from '@/hooks/use-path-composer';
import type { MessageAttachment, ProviderKind, RuntimeMode } from '@launcher/client';
import {
  rememberedModelTraits,
  rememberComposerSession,
  type ComposerPreferences,
} from '@launcher/client/composer-preferences';
import * as Haptics from 'expo-haptics';
import * as Crypto from 'expo-crypto';
import { router } from 'expo-router';
import { useEffect, useMemo, useRef, useState } from 'react';
import {
  ActivityIndicator,
  KeyboardAvoidingView,
  Platform,
  Pressable,
  StyleSheet,
  Text,
  View,
} from 'react-native';
import { useSafeAreaInsets } from 'react-native-safe-area-context';

import { AppSymbol } from '@/components/app-symbol';
import { ComposerAccessMenu } from '@/components/composer-access-menu';
import { ComposerAddMenu } from '@/components/composer-add-menu';
import { ComposerContextPicker } from '@/components/composer-context-picker';
import { useComposerLocalCommands } from '@/components/composer-command-sheets';
import { DaemonPickerSheet } from '@/components/daemon-picker-sheet';
import {
  ComposerCard,
  ComposerIconButton,
  SendButton,
} from '@/components/mobile-composer';
import { RemoteProjectPicker } from '@/components/remote-project-picker';
import { useScreenHeaderInset } from '@/components/screen-header';
import {
  ModelPickerSheet,
  ModelTraitsSheet,
  type ProviderModelSelection,
} from '@/components/session-option-sheets';
import { Sheet, SheetRow } from '@/components/sheet';
import { Radius, Spacing } from '@/constants/theme';
import { useAllProviderModels, useProviderCatalog, useTaskState, useWorkspaceBranches } from '@/hooks/use-daemon-data';
import { useComposerPicker } from '@/hooks/use-composer-picker';
import { useSyncedComposerDraft } from '@/hooks/use-synced-composer-draft';
import { useTheme } from '@/hooks/use-theme';
import { composerProviderPrompt } from '@/lib/composer-completion';
import { NewTaskDrafts, type NewTaskDraft } from '@/lib/composer-draft-sync';
import {
  loadComposerPreferences,
  loadNewTaskExtras,
  saveComposerPreferences,
  saveNewTaskExtras,
} from '@/lib/composer-preferences-store';
import { useDaemon } from '@/lib/daemon-context';
import { gitWorkspacePath, newTaskWorkspace, type WorktreeSelection } from '@/lib/mobile-runtime';
import {
  modelHasConfigurableTraits,
  type ModelTraitSelection,
} from '@/lib/model-traits';
import { useRuntime } from '@/lib/runtime-context';
import { providerLabel } from '@/lib/session-presentation';

type SheetKind =
  | 'daemon'
  | 'project'
  | 'model'
  | 'traits'
  | 'workspace'
  | 'branch';

export default function NewTaskScreen() {
  const { activeProfile } = useDaemon();
  const [drafts] = useState(() => new NewTaskDrafts(Crypto.randomUUID));
  const owner = activeProfile?.id ?? null;
  return <ProfileNewTask key={owner} draft={drafts.forProfile(owner)} />;
}

function ProfileNewTask({ draft }: { draft: NewTaskDraft }) {
  const [computerDraft] = useState(() => 'draft:' + Crypto.randomUUID());
  const theme = useTheme();
  const insets = useSafeAreaInsets();
  const headerInset = useScreenHeaderInset();
  const daemon = useDaemon();
  const runtime = useRuntime();
  const taskState = useTaskState();
  const catalog = useProviderCatalog();
  const [projectId, setProjectId] = useState(draft.projectId);
  const [provider, setProvider] = useState<ProviderKind | null>(null);
  const [model, setModel] = useState<string | null>(null);
  const [reasoningEffort, setReasoningEffort] = useState<string | null>(null);
  const [serviceTier, setServiceTier] = useState<string | null>(null);
  const [contextWindow, setContextWindow] = useState<string | null>(null);
  const [runtimeMode, setRuntimeMode] = useState<RuntimeMode>('fullAccess');
  const [worktree, setWorktree] = useState<WorktreeSelection | null>(null);
  const [restoredAddress, setRestoredAddress] = useState<string | null>(null);
  const [prompt, setPromptText] = useState(draft.text);
  const [attachments, setAttachments] = useState<MessageAttachment[]>(draft.attachments ?? []);
  function updateAttachments(items: MessageAttachment[]) {
    draft.attachments = items;
    setAttachments(items);
  }
  function setPrompt(value: string) {
    if (!value) updateAttachments([]);
    draft.text = value;
    setPromptText(value);
  }
  const [submitting, setSubmitting] = useState(false);
  const [openSheet, setOpenSheet] = useState<SheetKind | null>(null);
  const [projectPickerOpen, setProjectPickerOpen] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const installedProviders = useMemo(
    () => catalog.providers.filter((item) => item.installed).map((item) => item.id),
    [catalog.providers],
  );
  const modelCatalog = useAllProviderModels(installedProviders);
  const projects = taskState.data?.projects ?? [];
  const selectedProject = projects.find((item) => item.id === projectId);
  const preferencesReady = restoredAddress === daemon.activeProfile?.address;
  const gitRoot = preferencesReady
    ? gitWorkspacePath(selectedProject, taskState.data?.projectlessRoot)
    : null;
  const branches = useWorkspaceBranches(gitRoot);
  // A stale cached null must not discard isolation while its refresh is in flight.
  const snapshot = branches.isFetching || branches.isError ? undefined : branches.data;
  const { isolated, baseBranch, waiting } = newTaskWorkspace(
    projectId,
    worktree,
    gitRoot ? snapshot : null,
  );
  const showWorkspace = Boolean(snapshot) || isolated;
  const workspaceReady = preferencesReady && !waiting;

  useEffect(() => {
    if (!taskState.data) return;
    if (!projectId || !projects.some((project) => project.id === projectId)) {
      setProjectId(projects[0]?.id ?? null);
    }
  }, [projectId, projects, taskState.data]);

  useEffect(() => {
    if (selectedProject) draft.projectId = selectedProject.id;
  }, [draft, selectedProject]);

  useEffect(() => {
    if (selectedProject && worktree && !isolated) setWorktree(null);
  }, [selectedProject, worktree, isolated]);

  useEffect(() => {
    if (provider && installedProviders.includes(provider)) return;
    const preferred = installedProviders.includes('codex') ? 'codex' : installedProviders[0];
    if (preferred) {
      setProvider(preferred);
      setModel(null);
      setReasoningEffort(null);
      setServiceTier(null);
      setContextWindow(null);
    }
  }, [installedProviders, provider]);

  // Restore the last-used composition (provider/model traits via the shared
  // composer preferences, plus mobile extras) once per daemon.
  const restoredFor = useRef<string | null>(null);
  const preferencesRef = useRef<ComposerPreferences | null>(null);
  useEffect(() => {
    const profileKey = daemon.activeProfile?.id;
    if (!profileKey || restoredFor.current === profileKey) return;
    restoredFor.current = profileKey;
    preferencesRef.current = null;
    setRestoredAddress(null);
    void (async () => {
      const [prefs, extras] = await Promise.all([
        loadComposerPreferences(profileKey),
        loadNewTaskExtras(profileKey),
      ]);
      if (restoredFor.current !== profileKey) return;
      setRuntimeMode(extras.runtimeMode);
      setWorktree(extras.isolated && extras.projectId
        ? { projectId: extras.projectId, baseBranch: null }
        : null);
      if (extras.projectId && !draft.text && !draft.tracker.dirty) setProjectId(extras.projectId);
      setProvider(prefs.lastProvider);
      setModel(prefs.lastModel);
      setReasoningEffort(prefs.lastReasoningEffort);
      setServiceTier(prefs.lastServiceTier);
      setContextWindow(prefs.lastContextWindow);
      preferencesRef.current = prefs;
      setRestoredAddress(profileKey);
    })().catch(() => {
      // Unavailable device storage must not prevent starting a local task.
      if (restoredFor.current === profileKey) setRestoredAddress(profileKey);
    });
  }, [daemon.activeProfile?.id]);

  // Unlike the web SPA, this screen unmounts between visits, so every choice
  // persists as it is made — not only when a task is created.
  useEffect(() => {
    const profileKey = daemon.activeProfile?.id;
    if (!profileKey || restoredAddress !== profileKey) return;
    const timer = setTimeout(() => {
      void loadComposerPreferences(profileKey).then((stored) => {
        const prefs = preferencesRef.current ?? stored;
        let next: ComposerPreferences = {
          ...prefs,
          ...(provider ? { lastProvider: provider } : {}),
          lastModel: model,
          lastReasoningEffort: reasoningEffort,
          lastServiceTier: serviceTier,
          lastContextWindow: contextWindow,
        };
        if (provider && model) {
          next = rememberComposerSession(next, {
            provider,
            model,
            reasoning_effort: reasoningEffort,
            service_tier: serviceTier,
            context_window: contextWindow,
          });
        }
        preferencesRef.current = next;
        return saveComposerPreferences(profileKey, next);
      }).catch(() => {});
      // Do not overwrite a restored workspace while the project list is loading.
      if (selectedProject) {
        void saveNewTaskExtras(profileKey, {
          runtimeMode,
          isolated,
          projectId: selectedProject.id,
        }).catch(() => {});
      }
    }, 300);
    return () => clearTimeout(timer);
  }, [
    contextWindow,
    daemon.activeProfile?.id,
    isolated,
    model,
    provider,
    reasoningEffort,
    restoredAddress,
    runtimeMode,
    selectedProject,
    serviceTier,
  ]);

  // Cross-device draft: hydrate again whenever this surface becomes active,
  // but persist only real local edits. Echoing a hydrated value would let a
  // backgrounded mobile client resurrect it after desktop submits it.
  const draftSync = useSyncedComposerDraft({
    newTask: draft,
    flushOnUnmount: true,
    target: selectedProject
      ? { type: 'newSession', projectId: selectedProject.id }
      : null,
    text: prompt,
    carryAcrossTargets: true,
    attachments,
    onHydrate: (synchronized) => { setPrompt(synchronized.text); updateAttachments(synchronized.attachments); },
    onError: setError,
    submitting,
  });
  const paths = usePathComposer({
    text: prompt, attachments, workspace: selectedProject?.path, target: selectedProject?.id ?? 'new-task',
    onEdit: (next) => { draftSync.markEdited(); setPrompt(next.text); updateAttachments(next.attachments); },
    onError: setError,
  });
  const contextPicker = useComposerPicker({
    text: paths.view.text,
    onChangeText: paths.onChangeText,
    provider,
    root: selectedProject?.path ?? null,
    contextKey: selectedProject?.id ?? 'new-task',
  });

  function pick(apply: () => void) {
    return () => {
      void Haptics.selectionAsync();
      apply();
      setOpenSheet(null);
    };
  }

  function applyModelSelection(selection: ProviderModelSelection) {
    let preferences = preferencesRef.current;
    if (preferences && provider && model) {
      preferences = rememberComposerSession(preferences, {
        provider,
        model,
        reasoning_effort: reasoningEffort,
        service_tier: serviceTier,
        context_window: contextWindow,
      });
      preferencesRef.current = preferences;
    }
    const remembered = preferences && selection.model
      ? rememberedModelTraits(preferences, selection.provider, selection.model)
      : undefined;
    setProvider(selection.provider);
    setModel(selection.model);
    setReasoningEffort(remembered ? remembered.reasoningEffort : selection.reasoningEffort);
    setServiceTier(remembered ? remembered.serviceTier : selection.serviceTier);
    setContextWindow(remembered ? remembered.contextWindow : selection.contextWindow);
  }

  function applyModelTraits(changes: Partial<ModelTraitSelection>) {
    if (changes.reasoningEffort !== undefined) setReasoningEffort(changes.reasoningEffort);
    if (changes.serviceTier !== undefined) setServiceTier(changes.serviceTier);
    if (changes.contextWindow !== undefined) setContextWindow(changes.contextWindow);
  }

  async function start() {
    if (paths.pending) return;
    const value = paths.doc.attachments.length ? paths.doc.text : prompt.trim();
    if (!selectedProject || !provider || !value || !workspaceReady || submitting) return;
    setSubmitting(true);
    setError(null);
    try {
      const commands = paths.view.text.trimStart().startsWith('/') ? await contextPicker.getCommands() : [];
      if (!paths.doc.attachments.length && await localCommands.execute(value, commands)) {
        setSubmitting(false);
        return;
      }
      const session = await runtime.createTask(
        selectedProject.id,
        provider,
        isolated,
        value,
        {
          computerDraft,
          model,
          reasoningEffort,
          serviceTier,
          contextWindow,
          runtimeMode,
          baseBranch,
        },
        composerProviderPrompt(provider, value, commands, paths.doc.attachments),
        paths.doc.attachments,
      );
      await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Success);
      const profileKey = daemon.activeProfile?.id;
      if (profileKey) {
        void loadComposerPreferences(profileKey).then((stored) => {
          const prefs = preferencesRef.current ?? stored;
          let next = rememberComposerSession(prefs, session);
          if (!session.model) {
            next = {
              ...next,
              lastProvider: session.provider,
              lastModel: null,
              lastReasoningEffort: session.reasoning_effort ?? null,
              lastServiceTier: session.service_tier ?? null,
              lastContextWindow: session.context_window ?? null,
            };
          }
          preferencesRef.current = next;
          return saveComposerPreferences(profileKey, next);
        }).catch(() => {});
        void saveNewTaskExtras(profileKey, {
          runtimeMode,
          isolated,
          projectId: selectedProject.id,
        }).catch(() => {});
      }
      const current = draftSync.removeSubmittedDraft();
      setSubmitting(false);
      if (!current) return;
      setPrompt('');
      router.push({ pathname: '/session/[id]', params: { id: session.id } });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      await Haptics.notificationAsync(Haptics.NotificationFeedbackType.Error);
      setSubmitting(false);
    }
  }

  const providerModels = modelCatalog.find((entry) => entry.id === provider)?.models ?? [];
  const activeModel = model
    ? providerModels.find((item) => item.id === model)
    : providerModels.find((item) => item.is_default) ?? providerModels[0];
  const localCommands = useComposerLocalCommands({
    provider,
    model: activeModel,
    serviceTier,
    runtimeMode,
    contextKey: selectedProject?.id ?? 'new-task',
    onServiceTier: setServiceTier,
    onGoal: async (operation) => {
      if (!selectedProject || !provider) throw new Error('Choose a project and model first');
      if (!workspaceReady) throw new Error('Wait for workspace detection or choose Work locally');
      const session = await runtime.createTask(selectedProject.id, provider, isolated, '', {
        model, reasoningEffort, serviceTier, contextWindow, runtimeMode, baseBranch, computerDraft,
      });
      await runtime.sendGoalOperation(session, operation);
      router.push({ pathname: '/session/[id]', params: { id: session.id } });
    },
    onClear: () => {
      draftSync.markEdited();
      setPrompt('');
    },
  });
  const modelLabel = !provider
    ? catalog.isPending ? 'Checking agents…' : 'No agents installed'
    : activeModel?.name ?? model ?? providerLabel(provider);
  const branchLabel = baseBranch
    ?? snapshot?.default_branch
    ?? snapshot?.current
    ?? 'Default branch';
  const startDisabled = paths.pending || !selectedProject || !provider || !paths.doc.text.trim() || !workspaceReady || submitting;

  return (
    <KeyboardAvoidingView
      behavior={Platform.OS === 'ios' ? 'padding' : undefined}
      style={[styles.screen, { backgroundColor: theme.background }]}>
      {/* Title and back button are the native navigation bar's; keep clear of it. */}
      <View style={{ height: headerInset }} />
      <View style={styles.spacer} />

      <View style={styles.rows}>
        <SelectorRow
          icon={{ ios: 'laptopcomputer', android: 'laptop_mac', web: 'laptop_mac' }}
          label="Daemon"
          disabled={submitting}
          loading={
            daemon.phase === 'connecting'
            || daemon.phase === 'booting'
            || daemon.phase === 'reconnecting'
          }
          value={daemon.activeProfile?.name ?? 'Add a daemon'}
          onPress={() => setOpenSheet('daemon')}
        />
        <SelectorRow
          icon={{ ios: 'folder', android: 'folder', web: 'folder' }}
          label="Project"
          disabled={submitting}
          loading={taskState.isPending || !preferencesReady}
          value={selectedProject?.name ?? 'Choose a project'}
          onPress={() => setOpenSheet('project')}
        />
        <SelectorRow
          icon={{ ios: 'sparkle', android: 'auto_awesome', web: 'auto_awesome' }}
          label="Model"
          loading={catalog.isPending}
          value={modelLabel}
          onPress={() => setOpenSheet('model')}
        />
        {showWorkspace && (
          <SelectorRow
            icon={{ ios: 'laptopcomputer', android: 'laptop_mac', web: 'laptop_mac' }}
            label="Workspace"
            disabled={submitting}
            value={waiting
              ? branches.isError ? 'Worktree unavailable' : 'Checking worktree…'
              : isolated ? 'Isolated worktree' : 'Work locally'}
            onPress={() => setOpenSheet('workspace')}
          />
        )}
        {isolated && snapshot && (
          <SelectorRow
            icon={{ ios: 'arrow.triangle.branch', android: 'account_tree', web: 'account_tree' }}
            label="Base branch"
            disabled={submitting}
            value={branchLabel}
            onPress={() => setOpenSheet('branch')}
          />
        )}
      </View>

      <View style={[styles.composerShell, { paddingBottom: Math.max(insets.bottom, 10) }]}>
        {error && (
          <View
            accessibilityLiveRegion="polite"
            style={[styles.error, { backgroundColor: theme.dangerSoft }]}>
            <Text style={[styles.errorText, { color: theme.danger }]}>{error}</Text>
          </View>
        )}
        {__DEV__ && provider && <ComputerUseControls key={selectedProject?.id} provider={provider} draft={computerDraft} />}
        <ComposerCard
          {...paths.input(contextPicker.inputProps)}
          accessibilityLabel="Task prompt"
          autoFocus
          editable={!submitting}
          left={(
            <>
              <ComposerAddMenu
                disabled={submitting || daemon.phase !== 'connected' || !selectedProject || !provider}
                onChoose={paths.choose}
                onChooseContext={contextPicker.open}
              />
              {provider && <ComposerAccessMenu
                provider={provider}
                mode={runtimeMode}
                onApply={setRuntimeMode}
              />}
            </>
          )}
          placeholder={`Work on ${daemon.activeProfile?.name ?? 'your daemon'}`}
          right={(
            <>
              {activeModel && modelHasConfigurableTraits(activeModel) && (
                <ComposerIconButton
                  icon={{ ios: 'speedometer', android: 'speed', web: 'speed' }}
                  label="Model options"
                  onPress={() => setOpenSheet('traits')}
                />
              )}
              <SendButton
                busy={submitting}
                disabled={startDisabled}
                label="Start task"
                onPress={() => void start()}
              />
            </>
          )}
        />
      </View>

      <DaemonPickerSheet
        onDismiss={() => setOpenSheet(null)}
        visible={openSheet === 'daemon'}
      />

      <Sheet onDismiss={() => setOpenSheet(null)} title="Project" visible={openSheet === 'project'}>
        {projects.map((project) => (
          <SheetRow
            description={project.path}
            key={project.id}
            label={project.name}
            onPress={pick(() => setProjectId(project.id))}
            selected={project.id === projectId}
          />
        ))}
        <SheetRow
          description="Pick any folder on the daemon host, or create an empty workspace"
          label="Browse daemon host…"
          leading={(
            <AppSymbol
              name={{ ios: 'externaldrive', android: 'hard_drive', web: 'hard_drive' }}
              size={16}
              tintColor={theme.textSecondary}
            />
          )}
          onPress={() => {
            setOpenSheet(null);
            setProjectPickerOpen(true);
          }}
        />
      </Sheet>

      <ModelPickerSheet
        model={model}
        onApply={applyModelSelection}
        onDismiss={() => setOpenSheet(null)}
        provider={provider}
        providers={installedProviders}
        visible={openSheet === 'model'}
      />

      {activeModel && (
        <ModelTraitsSheet
          model={activeModel}
          onApply={applyModelTraits}
          onDismiss={() => setOpenSheet(null)}
          selection={{ reasoningEffort, serviceTier, contextWindow }}
          visible={openSheet === 'traits'}
        />
      )}

      <Sheet onDismiss={() => setOpenSheet(null)} title="Workspace" visible={showWorkspace && openSheet === 'workspace'}>
        <SheetRow
          description="Run in the project checkout"
          label="Work locally"
          onPress={pick(() => setWorktree(null))}
          selected={!isolated}
        />
        <SheetRow
          description="A separate branch and folder that never touches the checkout"
          disabled={!snapshot}
          label="Isolated worktree"
          onPress={pick(() => {
            if (selectedProject && snapshot) setWorktree({ projectId: selectedProject.id, baseBranch });
          })}
          selected={isolated}
        />
        {waiting && branches.isError && (
          <SheetRow
            label="Retry worktree check"
            onPress={pick(() => void branches.refetch())}
          />
        )}
      </Sheet>

      <Sheet onDismiss={() => setOpenSheet(null)} title="Base branch" visible={isolated && !waiting && openSheet === 'branch'}>
        {openSheet === 'branch' && snapshot?.branches.map((branch) => (
          <SheetRow
            description={branch.name === snapshot.current ? 'Current branch' : undefined}
            key={branch.name}
            label={branch.name}
            onPress={pick(() => {
              if (selectedProject && isolated) setWorktree({ projectId: selectedProject.id, baseBranch: branch.name });
            })}
            selected={branch.name === (baseBranch ?? snapshot.default_branch ?? snapshot.current)}
          />
        ))}
      </Sheet>

      <RemoteProjectPicker
        visible={projectPickerOpen}
        onDismiss={() => setProjectPickerOpen(false)}
        onSelect={(project) => setProjectId(project.id)}
      />
      {localCommands.sheets}
      {paths.picker}
      <ComposerContextPicker {...contextPicker.picker} />
    </KeyboardAvoidingView>
  );
}

function SelectorRow({
  icon,
  label,
  value,
  onPress,
  loading = false,
  disabled = false,
}: {
  icon: Parameters<typeof AppSymbol>[0]['name'];
  label: string;
  value: string;
  onPress: () => void;
  loading?: boolean;
  disabled?: boolean;
}) {
  const theme = useTheme();
  return (
    <Pressable
      accessibilityLabel={`${label}: ${value}`}
      accessibilityRole="button"
      disabled={loading || disabled}
      onPress={onPress}
      style={({ pressed }) => [
        styles.row,
        { backgroundColor: pressed ? theme.overlay : 'transparent' },
      ]}>
      <AppSymbol name={icon} size={19} tintColor={theme.textSecondary} />
      {loading ? (
        <ActivityIndicator color={theme.textTertiary} size="small" />
      ) : (
        <Text numberOfLines={1} style={[styles.rowValue, { color: theme.text }]}>
          {value}
        </Text>
      )}
      <AppSymbol
        name={{ ios: 'chevron.up.chevron.down', android: 'unfold_more', web: 'unfold_more' }}
        size={13}
        tintColor={theme.textTertiary}
      />
    </Pressable>
  );
}

const styles = StyleSheet.create({
  screen: { flex: 1 },
  spacer: { flex: 1 },
  rows: { gap: 2, paddingBottom: 8, paddingHorizontal: Spacing.three },
  row: {
    alignItems: 'center',
    borderRadius: Radius.medium,
    flexDirection: 'row',
    gap: 14,
    minHeight: 52,
    paddingHorizontal: 6,
  },
  rowValue: { flexShrink: 1, fontSize: 16.5, fontWeight: '500' },
  composerShell: { paddingHorizontal: 12 },
  error: { borderRadius: Radius.medium, marginBottom: 8, padding: 11 },
  errorText: { fontSize: 12.5, fontWeight: '600', lineHeight: 17 },
  sheetSection: {
    fontSize: 11,
    fontWeight: '700',
    letterSpacing: 0.5,
    marginBottom: 4,
    marginHorizontal: 12,
    marginTop: 12,
  },
});
