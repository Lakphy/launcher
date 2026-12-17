import type {
  AgentSession,
  AgentInvocation,
  BranchSnapshot,
  Checkpoint,
  CommitSnapshot,
  ComposerDraftChange,
  ComposerDrafts,
  DaemonSettings,
  FileEntry,
  MessageAttachment,
  PlanUsage,
  Project,
  ProviderInspectSnapshot,
  ProviderKind,
  ProviderMcpConfig,
  ProviderProbe,
  ProviderResumeCursor,
  ProviderSessionHistory,
  ProviderSessionSummary,
  ProviderSkillDocument,
  QuotaSample,
  ReviewDiffData,
  ReviewDiffSource,
  ResponsePayload,
  RequestOptions,
  RuntimeMode,
  SessionMessageMatch,
  SequencedEvent,
  SlashCommand,
  UsageHistory,
  UsageWindow,
  LauncherClient,
  WorkingTreeEntry,
  WorkspaceOperation,
  WorkspaceResult,
} from '@launcher/client'
import { isProjectlessProject, PROJECTLESS_NAME } from './project-presentation'

export type TaskState = Extract<ResponsePayload, { type: 'taskState' }>
export type DaemonDirectory = Extract<WorkspaceResult, { type: 'directory' }>
export type WorkspaceRepositories = Extract<WorkspaceResult, { type: 'repositories' }>

// A turn checkpoint belongs to the original workspace, even if the review
// panel was showing a nested checkout immediately before it was opened.
function diffRepository(source: ReviewDiffSource, repository?: string | null) {
  return typeof source === 'string' ? repository : null
}

export const daemonKeys = {
  taskState: (address: string) => ['daemon', address, 'task-state'] as const,
  composerDrafts: (address: string) => ['daemon', address, 'composer-drafts'] as const,
  session: (address: string, sessionId: string) =>
    ['daemon', address, 'session', sessionId] as const,
  settings: (address: string) => ['daemon', address, 'settings'] as const,
  providers: (address: string) => ['daemon', address, 'providers'] as const,
  provider: (address: string, provider: ProviderKind, binaryOverride: string | null = null) =>
    [...daemonKeys.providers(address), 'catalog', provider, binaryOverride] as const,
  providerDetection: (
    address: string,
    provider: ProviderKind,
    binaryOverride: string | null = null,
  ) => [...daemonKeys.providers(address), 'detection', provider, binaryOverride] as const,
  providerInspect: (
    address: string,
    provider: ProviderKind,
    projectRoot: string | null = null,
    binaryOverride: string | null = null,
  ) => [...daemonKeys.providers(address), 'inspect', provider, projectRoot, binaryOverride] as const,
  planUsage: (address: string, provider: ProviderKind) =>
    ['daemon', address, 'plan-usage', provider] as const,
  quotaHistoryRoot: (address: string) =>
    ['daemon', address, 'quota-history'] as const,
  quotaHistory: (address: string, provider: ProviderKind) =>
    ['daemon', address, 'quota-history', provider] as const,
  usage: (address: string, window: UsageWindow, projectRootsKey = '') =>
    ['daemon', address, 'usage', JSON.stringify(window), projectRootsKey] as const,
  workspace: (address: string, cwd: string) =>
    ['daemon', address, 'workspace', cwd] as const,
  workspaceRepositories: (address: string, cwd: string) =>
    ['daemon', address, 'workspace-repositories', cwd] as const,
  sessionTurnRefsRoot: (address: string) =>
    ['daemon', address, 'session-turn-refs'] as const,
  sessionTurnRefs: (address: string, cwd: string, sessionId: string) =>
    [...daemonKeys.sessionTurnRefsRoot(address), cwd, sessionId] as const,
  composerSources: (address: string) => ['daemon', address, 'composer-sources'] as const,
  composerFiles: (address: string, cwd: string) =>
    [...daemonKeys.composerSources(address), 'files', cwd] as const,
  workspaceCommands: (address: string, cwd: string) =>
    [...daemonKeys.composerSources(address), 'commands', cwd] as const,
  slashCommands: (
    address: string,
    provider: ProviderKind,
    cwd: string,
    binaryOverride: string | null,
  ) => [...daemonKeys.workspaceCommands(address, cwd), provider, binaryOverride] as const,
  workspaceTree: (address: string, cwd: string, expanded: string[]) =>
    ['daemon', address, 'workspace-tree', cwd, ...[...expanded].sort()] as const,
  directory: (address: string, path: string | null) =>
    ['daemon', address, 'directory', path] as const,
  workspaceFile: (address: string, cwd: string, path: string) =>
    ['daemon', address, 'workspace-file', cwd, path] as const,
  workspaceDiffRoot: (address: string, cwd: string) =>
    ['daemon', address, 'workspace-diff', cwd] as const,
  workspaceDiff: (
    address: string,
    cwd: string,
    source: ReviewDiffSource = 'uncommitted',
    repository?: string | null,
  ) => {
    const root = diffRepository(source, repository)
    const key = [...daemonKeys.workspaceDiffRoot(address, cwd), JSON.stringify(source)] as const
    return root == null ? key : [...key, root] as const
  },
}

export async function loadTaskState(client: LauncherClient): Promise<TaskState> {
  return expectResponse(await client.request({ type: 'loadTaskState' }), 'taskState')
}

export async function loadComposerDrafts(client: LauncherClient): Promise<ComposerDrafts> {
  const response = expectResponse(
    await client.request({ type: 'loadComposerDrafts' }),
    'composerDrafts',
  )
  return response.drafts
}

export async function applyComposerDraftChanges(
  client: LauncherClient,
  changes: ComposerDraftChange[],
): Promise<void> {
  if (!changes.length) return
  expectResponse(await client.request({ type: 'applyComposerDraftChanges', changes }), 'ack')
}

export async function hydrateSession(
  client: LauncherClient,
  sessionId: string,
): Promise<AgentSession | null> {
  const response = expectResponse(
    await client.request({ type: 'hydrateSession', sessionId }),
    'session',
  )
  return response.session
}

export async function attachSession(
  client: LauncherClient,
  sessionId: string,
): Promise<{ runtimeId: string; supportsSteer: boolean; pendingChallenges?: SequencedEvent[] } | null> {
  const response = expectResponse(
    await client.request({ type: 'attachSession' }, sessionId),
    'sessionRuntime',
  )
  return response.runtimeId
    ? { runtimeId: response.runtimeId, supportsSteer: response.supportsSteer, pendingChallenges: response.pendingChallenges }
    : null
}

export async function searchSessionMessages(
  client: LauncherClient,
  query: string,
  limit = 40,
): Promise<SessionMessageMatch[]> {
  const response = expectResponse(
    await client.request({ type: 'searchSessionMessages', query, limit }),
    'sessionMessageMatches',
  )
  return response.matches
}

export async function listProviderSessions(
  client: LauncherClient,
  provider: ProviderKind,
  limit = 250,
): Promise<ProviderSessionSummary[]> {
  const response = expectResponse(
    await client.request({ type: 'listProviderSessions', provider, limit }),
    'providerSessions',
  )
  return response.sessions
}

export async function loadProviderSessionHistory(
  client: LauncherClient,
  summary: ProviderSessionSummary,
): Promise<ProviderSessionHistory> {
  const response = expectResponse(
    await client.request({
      type: 'loadProviderSession',
      cursor: summary.cursor,
      cwd: summary.cwd,
    }),
    'providerSessionHistory',
  )
  return response.history
}

export async function loadDaemonSettings(
  client: LauncherClient,
): Promise<DaemonSettings> {
  const response = expectResponse(await client.request({ type: 'getSettings' }), 'settings')
  return {
    ...response.settings,
    provider_binary_overrides: response.settings.provider_binary_overrides ?? {},
  }
}

export async function updateDaemonSettings(
  client: LauncherClient,
  settings: DaemonSettings,
): Promise<void> {
  expectResponse(await client.request({ type: 'updateSettings', settings }), 'ack')
}

export async function probeProvider(
  client: LauncherClient,
  provider: ProviderKind,
  settings: DaemonSettings,
  options: { discoverModels?: boolean; probeVersion?: boolean } = {},
): Promise<ProviderProbe & { version: string | null }> {
  const { discoverModels = true, probeVersion = true } = options
  const response = expectResponse(
    await client.request({
      type: 'probeProvider',
      provider,
      binaryOverride: settings.provider_binary_overrides?.[provider] ?? null,
      discoverModels,
      probeVersion,
    }),
    'providerProbe',
  )
  return { ...response.probe, version: response.version }
}

export async function inspectProvider(
  client: LauncherClient,
  provider: ProviderKind,
  projectRoot?: string | null,
  binaryOverride?: string | null,
): Promise<ProviderInspectSnapshot> {
  const response = expectResponse(
    await client.request({
      type: 'inspectProvider',
      provider,
      ...(projectRoot ? { projectRoot } : {}),
      ...(binaryOverride ? { binaryOverride } : {}),
    }),
    'providerInspection',
  )
  return response.snapshot
}

export async function refreshProviderModels(
  client: LauncherClient,
  provider: ProviderKind,
  binaryOverride: string | null,
): Promise<ProviderProbe & { version: string | null }> {
  const response = expectResponse(
    await client.request({
      type: 'refreshProviderModels',
      provider,
      binaryOverride,
    }),
    'providerProbe',
  )
  return { ...response.probe, version: response.version }
}

export async function updateProviderClient(
  client: LauncherClient,
  provider: ProviderKind,
  expectedPath: string,
  onUpdateProgress: RequestOptions['onUpdateProgress'],
) {
  const result = await client.request(
    { type: 'updateProviderClient', provider, expectedPath, reportProgress: true },
    undefined, undefined, { onUpdateProgress },
  )
  const response = result.type === 'providerUpdateFailed' ? result : expectResponse(result, 'providerProbe')
  return {
    fresh: { ...response.probe, version: response.version },
    failure: response.type === 'providerUpdateFailed' ? response.failure : null,
  }
}

export async function readProviderSkill(
  client: LauncherClient,
  provider: ProviderKind,
  path: string,
  projectRoot?: string | null,
): Promise<ProviderSkillDocument> {
  const response = expectResponse(
    await client.request({
      type: 'readProviderSkill',
      provider,
      path,
      ...(projectRoot ? { projectRoot } : {}),
    }),
    'providerSkillDocument',
  )
  return response.document
}

export async function upsertProviderSkill(
  client: LauncherClient,
  params: {
    provider: ProviderKind
    projectRoot?: string | null
    scope: string
    originalPath?: string | null
    name: string
    description: string
    body: string
  },
): Promise<void> {
  expectResponse(
    await client.request({
      type: 'upsertProviderSkill',
      provider: params.provider,
      scope: params.scope,
      name: params.name,
      description: params.description,
      body: params.body,
      ...(params.projectRoot ? { projectRoot: params.projectRoot } : {}),
      ...(params.originalPath ? { originalPath: params.originalPath } : {}),
    }),
    'ack',
  )
}

export async function deleteProviderSkill(
  client: LauncherClient,
  provider: ProviderKind,
  path: string,
  projectRoot?: string | null,
): Promise<void> {
  expectResponse(
    await client.request({
      type: 'deleteProviderSkill',
      provider,
      path,
      ...(projectRoot ? { projectRoot } : {}),
    }),
    'ack',
  )
}

export async function readProviderMcp(
  client: LauncherClient,
  params: {
    provider: ProviderKind
    projectRoot?: string | null
    name: string
    scope: string
    configPath?: string | null
  },
): Promise<ProviderMcpConfig> {
  const response = expectResponse(
    await client.request({
      type: 'readProviderMcp',
      provider: params.provider,
      name: params.name,
      scope: params.scope,
      ...(params.projectRoot ? { projectRoot: params.projectRoot } : {}),
      ...(params.configPath ? { configPath: params.configPath } : {}),
    }),
    'providerMcpConfig',
  )
  return response.config
}

export async function upsertProviderMcp(
  client: LauncherClient,
  params: {
    provider: ProviderKind
    projectRoot?: string | null
    originalName?: string | null
    config: ProviderMcpConfig
  },
): Promise<void> {
  expectResponse(
    await client.request({
      type: 'upsertProviderMcp',
      provider: params.provider,
      config: params.config,
      ...(params.projectRoot ? { projectRoot: params.projectRoot } : {}),
      ...(params.originalName ? { originalName: params.originalName } : {}),
    }),
    'ack',
  )
}

export async function deleteProviderMcp(
  client: LauncherClient,
  params: {
    provider: ProviderKind
    projectRoot?: string | null
    name: string
    scope: string
    configPath?: string | null
  },
): Promise<void> {
  expectResponse(
    await client.request({
      type: 'deleteProviderMcp',
      provider: params.provider,
      name: params.name,
      scope: params.scope,
      ...(params.projectRoot ? { projectRoot: params.projectRoot } : {}),
      ...(params.configPath ? { configPath: params.configPath } : {}),
    }),
    'ack',
  )
}

export async function setProviderMcpEnabled(
  client: LauncherClient,
  params: {
    provider: ProviderKind
    projectRoot?: string | null
    name: string
    scope: string
    configPath?: string | null
    enabled: boolean
  },
): Promise<void> {
  expectResponse(
    await client.request({
      type: 'setProviderMcpEnabled',
      provider: params.provider,
      name: params.name,
      scope: params.scope,
      enabled: params.enabled,
      ...(params.projectRoot ? { projectRoot: params.projectRoot } : {}),
      ...(params.configPath ? { configPath: params.configPath } : {}),
    }),
    'ack',
  )
}

export async function loadUsageHistory(
  client: LauncherClient,
  window: UsageWindow,
  projects: Project[],
): Promise<UsageHistory> {
  const response = expectResponse(
    await client.request({
      type: 'loadUsageHistory',
      window,
      projectRoots: projects.map((project) => project.path),
    }),
    'usageHistory',
  )
  return response.history
}

export async function fetchPlanUsage(
  client: LauncherClient,
  provider: ProviderKind,
  settings: DaemonSettings,
  version: string | null,
  force = false,
): Promise<PlanUsage | null> {
  const response = expectResponse(
    await client.request({
      type: 'fetchPlanUsage',
      provider,
      binaryOverride: settings.provider_binary_overrides?.[provider] ?? null,
      cliVersion: version,
      ...(force ? { force: true } : {}),
    }),
    'planUsage',
  )
  return response.usage
}

export interface QuotaHistoryResponse {
  samples: QuotaSample[]
  providersWithData?: ProviderKind[]
}

export async function loadQuotaHistory(
  client: LauncherClient,
  provider: ProviderKind,
): Promise<QuotaHistoryResponse> {
  const response = expectResponse(
    await client.request({
      type: 'loadQuotaHistory',
      provider,
    }),
    'quotaHistory',
  )
  return {
    samples: response.samples,
    providersWithData: response.providersWithData,
  }
}

export async function persistSession(
  client: LauncherClient,
  session: AgentSession,
  project?: Project,
): Promise<AgentSession> {
  // The daemon merges these keyed records in place. Sending only the changed
  // session keeps streaming checkpoints to one small RPC and cannot reorder
  // projects or overwrite another client's catalog.
  const response = expectResponse(
    await client.request({
      type: 'saveTaskState',
      projects: project ? [project] : [],
      liveSessionIds: [session.id],
      sessions: [session],
    }),
    'taskStateSaved',
  )
  return response.sessions.find((item) => item.id === session.id) ?? session
}

export async function removeSession(
  client: LauncherClient,
  sessionId: string,
): Promise<TaskState> {
  expectResponse(
    await client.request({ type: 'removeSession' }, sessionId),
    'ack',
  )
  return loadTaskState(client)
}

export async function listWorkspaceTree(
  client: LauncherClient,
  root: string,
  expandedPaths: string[],
): Promise<WorkingTreeEntry[]> {
  const result = await workspaceRequest(client, {
    type: 'listTree',
    root,
    expanded_paths: expandedPaths,
  })
  if (result.type !== 'workingTree') throw new Error('The daemon returned an unexpected file tree')
  return result.entries
}

export async function browseDaemonDirectory(
  client: LauncherClient,
  path: string | null,
): Promise<DaemonDirectory> {
  const result = await workspaceRequest(client, {
    type: 'browseDirectory',
    path,
  })
  if (result.type !== 'directory') {
    throw new Error('The daemon returned an unexpected directory response')
  }
  return result
}

export async function readWorkspaceTextFile(
  client: LauncherClient,
  root: string,
  relativePath: string,
): Promise<{ content: string; version?: string }> {
  const result = await workspaceRequest(client, {
    type: 'readTextFile',
    root,
    relative_path: relativePath,
  })
  if (result.type !== 'textFile') throw new Error('The daemon returned an unexpected file response')
  return result
}

export async function writeWorkspaceTextFile(
  client: LauncherClient,
  root: string,
  relativePath: string,
  content: string,
  expectedVersion: string,
): Promise<string> {
  const result = await workspaceRequest(client, {
    type: 'writeTextFile',
    root,
    relative_path: relativePath,
    content,
    expected_version: expectedVersion,
  })
  if (result.type !== 'textFileWritten') throw new Error('The daemon returned an unexpected file response')
  return result.version
}

export async function inspectWorkspaceBranches(
  client: LauncherClient,
  cwd: string,
): Promise<BranchSnapshot | null> {
  const result = await workspaceRequest(client, { type: 'inspectBranches', cwd })
  if (result.type !== 'branches') throw new Error('The daemon returned an unexpected Git response')
  return result.snapshot
}

export async function inspectWorkspaceRepositories(
  client: LauncherClient,
  cwd: string,
): Promise<WorkspaceRepositories | null> {
  const result = await workspaceRequest(client, { type: 'inspectBranches', cwd, recursive: true })
  // Older daemons ignore recursive. Keep their workspace-level picker and
  // diff usable, without suggesting that the selected checkout is writable.
  if (result.type === 'branches') return null
  if (result.type !== 'repositories') throw new Error('The daemon returned an unexpected Git response')
  return result
}

export async function listSessionTurnRefs(
  client: LauncherClient,
  cwd: string,
  sessionId: string,
): Promise<number[]> {
  const result = await workspaceRequest(client, {
    type: 'sessionTurnRefs',
    cwd,
    session_id: sessionId,
  })
  if (result.type !== 'turnRefs') {
    throw new Error('The daemon returned an unexpected checkpoint response')
  }
  return result.turn_counts
}

export async function captureTurnStart(
  client: LauncherClient,
  cwd: string,
  sessionId: string,
  turnCount: number,
): Promise<boolean | undefined> {
  const result = await workspaceRequest(client, {
    type: 'captureTurnStart',
    cwd,
    session_id: sessionId,
    turn_count: turnCount,
    report_available: true,
  })
  if (result.type === 'bool') return result.value
  // A legacy Ack does not tell us whether a ref was created.
  if (result.type !== 'ack') {
    throw new Error('The daemon returned an unexpected checkpoint response')
  }
}

export async function captureTurnCheckpoint(
  client: LauncherClient,
  cwd: string,
  sessionId: string,
  turnCount: number,
): Promise<Checkpoint> {
  const result = await workspaceRequest(client, {
    type: 'captureTurn',
    cwd,
    session_id: sessionId,
    turn_count: turnCount,
  })
  if (result.type !== 'checkpoint') {
    throw new Error('The daemon returned an unexpected checkpoint response')
  }
  return result.checkpoint
}

export async function listComposerFiles(
  client: LauncherClient,
  root: string,
  cap = 50_000,
): Promise<FileEntry[]> {
  const result = await workspaceRequest(client, { type: 'listProjectFiles', root, cap })
  if (result.type !== 'projectFiles') {
    throw new Error('The daemon returned an unexpected project-file response')
  }
  return result.entries
}

export async function discoverComposerCommands(
  client: LauncherClient,
  provider: ProviderKind,
  projectRoot: string,
  binaryOverride: string | null,
): Promise<SlashCommand[]> {
  const result = await workspaceRequest(client, {
    type: 'discoverSlashCommands',
    provider,
    project_root: projectRoot,
    binary_override: binaryOverride,
  })
  if (result.type !== 'slashCommands') {
    throw new Error('The daemon returned an unexpected slash-command response')
  }
  return result.commands
}

export async function checkoutWorkspaceBranch(
  client: LauncherClient,
  cwd: string,
  branch: string,
  create = false,
  repository?: string,
): Promise<BranchSnapshot> {
  const result = await workspaceRequest(client, {
    type: 'checkoutBranch',
    cwd,
    ...(repository ? { repository } : {}),
    branch,
    create,
  })
  if (result.type !== 'branchChanged') throw new Error('The daemon returned an unexpected branch response')
  return result.snapshot
}

export async function collectWorkspaceDiff(
  client: LauncherClient,
  cwd: string,
  source: ReviewDiffSource = 'uncommitted',
  repository?: string | null,
): Promise<ReviewDiffData> {
  const root = diffRepository(source, repository)
  const result = await workspaceRequest(client, {
    type: 'collectReviewDiff',
    cwd,
    source,
    ...(root != null ? { repository: root } : {}),
  })
  if (result.type !== 'reviewDiff') throw new Error('The daemon returned an unexpected diff response')
  return result.data
}

export async function setReviewFileStaged(
  client: LauncherClient,
  cwd: string,
  repository: string,
  relativePath: string,
  staged: boolean,
): Promise<void> {
  const result = await workspaceRequest(client, {
    type: 'setReviewFileStaged',
    cwd,
    repository,
    relative_path: relativePath,
    staged,
  })
  if (result.type !== 'ack') throw new Error('The daemon returned an unexpected Git response')
}

export async function fetchRepository(client: LauncherClient, repository: string): Promise<void> {
  const result = await workspaceRequest(client, { type: 'fetch', cwd: repository })
  if (result.type !== 'ack') throw new Error('The daemon returned an unexpected Git response')
}

export async function pullRepository(client: LauncherClient, repository: string): Promise<void> {
  const result = await workspaceRequest(client, { type: 'pull', cwd: repository })
  if (result.type !== 'ack') throw new Error('The daemon returned an unexpected Git response')
}

export async function inspectWorkspaceCommit(
  client: LauncherClient,
  cwd: string,
  repository?: string | null,
): Promise<CommitSnapshot> {
  const result = await workspaceRequest(client, {
    type: 'inspectCommit',
    cwd,
    ...(repository != null ? { repository } : {}),
  })
  if (result.type !== 'commitSnapshot') {
    throw new Error('The daemon returned an unexpected commit response')
  }
  return result.snapshot
}

export async function generateWorkspaceCommitMessage(
  client: LauncherClient,
  cwd: string,
  includeUnstaged: boolean,
  invocation: AgentInvocation,
  repository?: string | null,
): Promise<string> {
  const result = await workspaceRequest(client, {
    type: 'generateCommitMessage',
    cwd,
    ...(repository != null ? { repository } : {}),
    include_unstaged: repository == null && includeUnstaged,
    invocation,
  })
  if (result.type !== 'commitMessage') {
    throw new Error('The daemon returned an unexpected commit-message response')
  }
  return result.message
}

export async function commitWorkspace(
  client: LauncherClient,
  cwd: string,
  message: string,
  includeUnstaged: boolean,
  push: boolean,
  repository?: string | null,
  expectedRevision?: string,
): Promise<void> {
  // Explicit review writes are staged-only and must never fall back to a
  // plain commit in the parent if the daemon rejects the selected repository.
  const guard = expectedRevision === undefined ? {} : { expected_revision: expectedRevision }
  const result = await workspaceRequest(client, repository != null
    ? { type: 'reviewCommit', cwd, repository, message, push, ...guard }
    : { type: 'commit', cwd, message, include_unstaged: includeUnstaged, push, ...guard })
  if (result.type !== 'ack') throw new Error('The daemon returned an unexpected commit response')
}

export async function pushWorkspace(
  client: LauncherClient,
  cwd: string,
  repository?: string | null,
  expectedRevision?: string,
): Promise<void> {
  const guard = expectedRevision === undefined ? {} : { expected_revision: expectedRevision }
  const result = await workspaceRequest(client, repository != null
    ? { type: 'reviewPush', cwd, repository, ...guard }
    : { type: 'push', cwd, ...guard })
  if (result.type !== 'ack') throw new Error('The daemon returned an unexpected push response')
}

async function workspaceRequest(
  client: LauncherClient,
  operation: WorkspaceOperation,
): Promise<WorkspaceResult> {
  const response = expectResponse(
    await client.request({ type: 'workspace', operation }),
    'workspace',
  )
  return response.result
}

export async function createProjectlessWorkspace(
  client: LauncherClient,
): Promise<string> {
  const response = expectResponse(
    await client.request({
      type: 'workspace',
      operation: { type: 'createProjectlessWorkspace', prompt: null },
    }),
    'workspace',
  )
  if (response.result.type !== 'projectlessWorkspace') {
    throw new Error('The daemon returned an unexpected workspace result')
  }
  return response.result.cwd
}

export async function materializeWorktree(
  client: LauncherClient,
  session: AgentSession,
  project: Project,
  prompt: string,
): Promise<AgentSession> {
  if (session.workspace?.kind !== 'newWorktree') return session
  const response = expectResponse(
    await client.request({
      type: 'workspace',
      operation: {
        type: 'createWorktree',
        project_path: project.path,
        project_id: project.id,
        session_id: session.id,
        prompt,
        base_branch: session.workspace.baseBranch ?? null,
      },
    }),
    'workspace',
  )
  if (response.result.type !== 'worktreeCreated') {
    throw new Error('The daemon returned an unexpected worktree result')
  }
  return {
    ...session,
    workspace: {
      kind: 'worktree',
      path: response.result.worktree.path,
      branch: response.result.worktree.branch,
    },
  }
}

export function providerCursorId(cursor: ProviderResumeCursor): string {
  return 'threadId' in cursor ? cursor.threadId : cursor.sessionId
}

export function createProject(path: string, options: { projectless?: boolean } = {}): Project {
  const input = path.trim()
  if (!input.startsWith('/') && !/^[a-z]:[\\/]/i.test(input)) {
    throw new Error('Enter an absolute path on the daemon host')
  }
  const normalized = input === '/' ? input : input.replace(/[\\/]+$/, '')
  const name = options.projectless
    ? PROJECTLESS_NAME
    : normalized.split(/[\\/]/).filter(Boolean).at(-1) ?? 'Project'
  return {
    id: crypto.randomUUID(),
    name,
    path: normalized,
    created_at: unixTime(),
  }
}

export async function persistProject(
  client: LauncherClient,
  candidate: Project,
): Promise<{ project: Project; taskState: TaskState }> {
  const current = await loadTaskState(client)
  const existing = current.projects.find((project) => project.path === candidate.path)
  if (existing) return { project: existing, taskState: current }

  const projects = [...current.projects, candidate]
  expectResponse(
    await client.request({
      type: 'saveTaskState',
      projects,
      liveSessionIds: current.sessions.map((session) => session.id),
      sessions: [],
    }),
    'taskStateSaved',
  )
  return {
    project: candidate,
    taskState: { ...current, projects },
  }
}

export function selectableProjects(
  projects: Project[],
  selected?: Project,
  projectlessRoot?: string | null,
): Project[] {
  const choices = selected
    ? [selected, ...projects.filter((project) => project.id !== selected.id)]
    : projects
  let hasProjectless = false
  return choices.filter((project, index) => {
    if (choices.findIndex((candidate) => candidate.id === project.id) !== index) return false
    if (!isProjectlessProject(project, projectlessRoot)) return true
    if (hasProjectless) return false
    hasProjectless = true
    return true
  })
}

export function createSession(
  projectId: string,
  provider: ProviderKind,
  isolated: boolean,
): AgentSession {
  const now = unixTime()
  return {
    id: crypto.randomUUID(),
    title: 'New task',
    auto_title: null,
    project_id: projectId,
    workspace: isolated ? { kind: 'newWorktree' } : { kind: 'local' },
    provider,
    model: null,
    runtime_mode: 'fullAccess',
    reasoning_effort: null,
    service_tier: null,
    context_window: null,
    agent_preset: null,
    status: 'idle',
    created_at: now,
    updated_at: now,
    last_reply_at: null,
    provider_cursor: null,
    available_commands: [],
    context_usage: null,
    provider_session_id: null,
    messages: [],
    transcript_blocks: [],
    turns: [],
    queued_messages: [],
  }
}

export function createResumedSession(
  projectId: string,
  summary: ProviderSessionSummary,
  history: ProviderSessionHistory,
  runtimeMode: RuntimeMode = 'fullAccess',
): AgentSession {
  const now = unixTime()
  const createdAt = summary.created_at || now
  const updatedAt = Math.max(summary.updated_at, createdAt)
  const hasHistory = history.messages.length > 0 || history.turns.length > 0
  return {
    ...createSession(projectId, summary.cursor.provider, false),
    auto_title: summary.title,
    runtime_mode: runtimeMode,
    provider_cursor: summary.cursor,
    created_at: createdAt,
    updated_at: updatedAt,
    last_reply_at: hasHistory ? updatedAt : null,
    messages: history.messages,
    turns: history.turns,
  }
}

export function providerSessionNativeId(cursor: ProviderResumeCursor): string {
  return cursor.provider === 'amp' || cursor.provider === 'codex'
    ? cursor.threadId
    : cursor.sessionId
}

export function sameProviderSession(
  left: ProviderResumeCursor,
  right: ProviderResumeCursor,
): boolean {
  return left.provider === right.provider
    && providerSessionNativeId(left) === providerSessionNativeId(right)
}

export function beginTurn(
  session: AgentSession,
  prompt: string,
  attachments: MessageAttachment[] = [],
  queuedMessageId?: string,
): AgentSession {
  const now = unixTime()
  const turnId = crypto.randomUUID()
  const visiblePrompt = prompt.trim()
  const mentions = attachments.map((attachment) => `@${attachment.mention}`).join(' ')
  const providerPrompt = [visiblePrompt, mentions].filter(Boolean).join(' ')
  const autoTitle =
    session.messages.length === 0 && session.title === 'New task' && !session.auto_title
      ? promptTitle(visiblePrompt || attachments[0]?.name || '')
      : session.auto_title
  return {
    ...session,
    ...(queuedMessageId ? {
      queued_messages: session.queued_messages?.filter((row) => row.id !== queuedMessageId),
    } : {}),
    auto_title: autoTitle,
    status: 'connecting',
    updated_at: now,
    last_reply_at: now,
    messages: [
      ...session.messages,
      {
        id: queuedMessageId ?? crypto.randomUUID(),
        turn_id: turnId,
        role: 'user',
        content: providerPrompt,
        display_content: attachments.length ? visiblePrompt : null,
        attachments,
        created_at: now,
        streaming: false,
      },
    ],
    turns: [
      ...session.turns,
      {
        id: turnId,
        turn_count: session.turns.length + 1,
        status: 'running',
        provider_turn_started: false,
        provider_resume_at: null,
        started_at: now,
        completed_at: null,
        checkpoint: null,
      },
    ],
  }
}

export function displayTitle(session: AgentSession): string {
  if (session.title !== 'New task' && session.title.trim()) return session.title
  return session.auto_title?.trim() || 'New Task'
}

export function sessionCwd(session: AgentSession, project: Project): string {
  return session.workspace?.kind === 'worktree' ? session.workspace.path : project.path
}

export async function renameSessionRuntime(
  client: LauncherClient,
  sessionId: string,
  runtimeId: string,
  title: string,
): Promise<void> {
  expectResponse(
    await client.request({ type: 'renameSession', title }, sessionId, runtimeId),
    'ack',
  )
}

export async function deleteSessionRefs(
  client: LauncherClient,
  cwd: string,
  sessionId: string,
): Promise<void> {
  await workspaceRequest(client, { type: 'deleteSessionRefs', cwd, session_id: sessionId }).catch(
    () => {},
  )
}

export async function sweepBlobs(client: LauncherClient): Promise<void> {
  await client.request({ type: 'sweepBlobs' }).catch(() => {})
}

export function unixTime() {
  return Math.floor(Date.now() / 1_000)
}

function promptTitle(prompt: string): string | null {
  let title = prompt.trim().split(/\s+/).slice(0, 7).join(' ')
  if (!title) return null
  if ([...title].length > 54) title = `${[...title].slice(0, 53).join('')}…`
  return title
}

function expectResponse<T extends ResponsePayload['type']>(
  response: ResponsePayload,
  type: T,
): Extract<ResponsePayload, { type: T }> {
  if (response.type !== type) {
    throw new Error(`Expected ${type}, received ${response.type}`)
  }
  return response as Extract<ResponsePayload, { type: T }>
}
