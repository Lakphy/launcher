import { supportsMcp, type DaemonSettings, type LauncherClient, type ProviderKind, type ProviderSkillDocument } from '@launcher/client';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useMemo, useRef, useState } from 'react';
import { ActivityIndicator, Alert, Button, Pressable, ScrollView, StyleSheet, Switch, Text, TextInput, View } from 'react-native';

import { RemotePathPicker } from '@/components/remote-project-picker';
import { PROVIDERS, useDaemonSettings, useTaskState } from '@/hooks/use-daemon-data';
import { useTheme } from '@/hooks/use-theme';
import { daemonKeys } from '@/lib/daemon-api';
import { useDaemon } from '@/lib/daemon-context';
import {
  mcpDraft, parseMcp, providerEditor, providerSettings, workspaceTargets,
  type McpDraft, type WorkspaceTarget,
} from '@/lib/provider-settings';
import { providerLabel } from '@/lib/session-presentation';

function Choices({ items, value, select, disabled }: {
  items: { key: string; name: string }[];
  value: string;
  select: (key: string) => void;
  disabled?: boolean;
}) {
  const theme = useTheme();
  return <ScrollView horizontal keyboardShouldPersistTaps="handled" contentContainerStyle={{ gap: 6 }}>
    {items.map(item => (
      <Pressable key={item.key} accessibilityRole="button"
        accessibilityState={{ selected: item.key === value, disabled }}
        disabled={disabled} onPress={() => select(item.key)}
        style={[styles.choice, { backgroundColor: item.key === value ? theme.inverse : theme.surfaceMuted }]}>
        <Text style={{ color: item.key === value ? theme.onInverse : theme.text }}>{item.name}</Text>
      </Pressable>
    ))}
  </ScrollView>;
}

function Field({ label, value, change, multiline = false, disabled = false }: {
  label: string; value?: string; change: (value: string) => void; multiline?: boolean; disabled?: boolean;
}) {
  const theme = useTheme();
  return <View style={{ gap: 6 }}>
    <Text style={{ color: theme.textSecondary }}>{label}</Text>
    <TextInput accessibilityLabel={label} editable={!disabled}
      autoCapitalize="none" autoCorrect={false} autoComplete="off" spellCheck={false}
      value={value ?? ''} multiline={multiline} onChangeText={change}
      style={[styles.field, multiline && styles.multiline, { color: theme.text, backgroundColor: theme.surfaceMuted }]} />
  </View>;
}

export default function ProviderSettingsScreen() {
  const { client, activeProfile, phase } = useDaemon();
  const settings = useDaemonSettings();
  const state = useTaskState();
  const theme = useTheme();
  const [provider, setProvider] = useState<ProviderKind>('codex');
  const [workspace, setWorkspace] = useState('global');
  const [locked, setLocked] = useState(false);
  const targets = useMemo(() => workspaceTargets(state.data), [state.data]);
  const target = targets.find(item => item.key === workspace);
  const connected = client && activeProfile && phase === 'connected';
  const message = !connected ? 'Connect to the daemon to edit its settings.' :
    settings.error?.message ?? state.error?.message;
  return <ScrollView contentInsetAdjustmentBehavior="automatic" keyboardShouldPersistTaps="handled"
    automaticallyAdjustKeyboardInsets contentContainerStyle={styles.content} style={{ backgroundColor: theme.background }}>
    <Text style={[styles.title, { color: theme.text }]}>{activeProfile?.name}</Text>
    <Text selectable style={{ color: theme.textSecondary }}>{activeProfile?.address}</Text>
    {message && <Text accessibilityRole="alert" style={{ color: theme.danger }}>{message}</Text>}
    {connected && <>
      <Choices items={PROVIDERS.map(key => ({ key, name: providerLabel(key) }))} disabled={locked}
        value={provider} select={id => setProvider(id as ProviderKind)} />
      <Choices items={targets} value={workspace} select={setWorkspace} disabled={locked} />
      {!target && <Text style={{ color: theme.danger }}>Choose an available workspace.</Text>}
      {target && settings.data && <SettingsEditor
        key={JSON.stringify([activeProfile.id, client.generation, provider, workspace, target.root])}
        profileId={activeProfile.id} client={client} provider={provider}
        target={target} settings={settings.data} lock={setLocked} />}
    </>}
  </ScrollView>;
}

type EditorProps = {
  client: LauncherClient; profileId: string; provider: ProviderKind;
  target: WorkspaceTarget; settings: DaemonSettings; lock: (locked: boolean) => void;
};

function SettingsEditor({ client, profileId, provider, target, settings, lock }: EditorProps) {
  const theme = useTheme();
  const queryClient = useQueryClient();
  const api = useMemo(() => providerEditor(client, provider, target.root), [client, provider, target.root]);
  const [patch, setPatch] = useState<{ base: DaemonSettings; enabled: boolean; binary: string }>();
  const saved = settings.provider_binary_overrides[provider];
  const draft = patch ?? { base: settings, enabled: !settings.disabled_providers.includes(provider), binary: saved ?? '' };
  const [picking, setPicking] = useState<'binary' | 'command' | 'folder'>();
  const [folder, setFolder] = useState<string>();
  const [busy, setBusy] = useState(false);
  const pending = useRef(false);
  const [error, setError] = useState('');
  const [result, setResult] = useState('');
  const [skill, setSkill] = useState<ProviderSkillDocument>();
  const [mcp, setMcp] = useState<McpDraft>();
  const [filter, setFilter] = useState('');
  const [limit, setLimit] = useState(24);
  const editing = Boolean(skill || mcp || patch || picking);
  useEffect(() => { lock(busy || editing); return () => lock(false); }, [busy, editing, lock]);
  useEffect(() => api.bind(), [api]);
  useEffect(() => client.service.registerSaveGuard(() => !busy && !editing), [client, busy, editing]);
  const inspection = useQuery({
    queryKey: [...daemonKeys.provider(profileId, provider), 'inspect', client.generation, target.root, saved],
    queryFn: () => api.inspect(saved), retry: false, gcTime: 0,
  });
  const snapshot = inspection.data;
  const text = { color: theme.text };
  const secondary = { color: theme.textSecondary };
  const label = [styles.title, text];
  const search = filter.trim().toLowerCase();
  const skills = snapshot?.skills.filter(item => item.name.toLowerCase().includes(search)) ?? [];
  const servers = snapshot?.mcpServers.filter(item => item.name.toLowerCase().includes(search)) ?? [];
  const invoke = async (action: () => Promise<void>) => {
    if (pending.current) return;
    pending.current = true;
    setBusy(true);
    setError('');
    setResult('');
    try { await action(); }
    catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
    finally { pending.current = false; setBusy(false); }
  };
  const save = (operation: () => Promise<unknown>) => invoke(async () => {
    await operation();
    setSkill(undefined);
    setMcp(undefined);
    setResult('Saved on the daemon.');
    await inspection.refetch();
  });
  const confirmDelete = (name: string, path: string, operation: () => Promise<unknown>) =>
    Alert.alert('Delete ' + name + '?', path, [
      { text: 'Cancel', style: 'cancel' },
      { text: 'Delete', style: 'destructive', onPress: () => void save(operation) },
    ]);
  const probe = async (effective: DaemonSettings) => {
    const { probe, version } = await api.probe(effective);
    const override = effective.provider_binary_overrides[provider] ?? null;
    queryClient.setQueryData([...daemonKeys.provider(profileId, provider), 'models', override], { ...probe, version });
    setResult(probe.installed
      ? [probe.path, version, probe.models.length + ' models'].filter(Boolean).join(' · ')
      : 'Provider not found on the host.');
  };
  const config = mcp?.config;
  const scope = target.root ? 'project' : 'user';
  const feedback = <>
    {busy && <ActivityIndicator accessibilityLabel="Saving or loading host configuration" />}
    {error && <Text accessibilityRole="alert" selectable style={{ color: theme.danger }}>{error}</Text>}
    {result && <Text selectable style={text}>{result}</Text>}
  </>;

  return <>
    <Text selectable style={secondary}>{target.root ?? 'Global configuration on this daemon'}</Text>
    <RemotePathPicker visible={Boolean(picking)} mode={picking === 'folder' ? 'directory' : 'file'}
      workspacePath={picking === 'folder' ? folder : target.root} onDismiss={() => setPicking(undefined)}
      onSelect={path => {
        if (picking === 'binary') setPatch({ ...draft, binary: path });
        if (picking === 'command' && mcp) setMcp({ ...mcp, config: { ...mcp.config, command: path } });
        setPicking(undefined);
      }} />
    {skill ? <>
      <Text style={label}>{skill.path ? 'Edit skill' : 'New skill'} · {skill.scope}</Text>
      {skill.path ? <Text selectable style={secondary}>{skill.path}</Text> : null}
      {!skill.path && !target.root && <Choices items={[{ key: 'user', name: 'User' }, { key: 'crossTool', name: 'Cross-tool' }]}
        value={skill.scope} disabled={busy} select={scope => setSkill({ ...skill, scope })} />}
      <Field label="Name" value={skill.name} disabled={busy} change={name => setSkill({ ...skill, name })} />
      <Field label="Description" value={skill.description} disabled={busy} change={description => setSkill({ ...skill, description })} />
      <Field label="Instructions" value={skill.body} disabled={busy} multiline change={body => setSkill({ ...skill, body })} />
      <Button title="Save skill" disabled={busy || !skill.name.trim()} onPress={() => void save(() => api.saveSkill(skill))} />
      <Button title="Cancel" disabled={busy} onPress={() => { setSkill(undefined); setError(''); }} />
      {feedback}
    </> : mcp && config ? <>
      <Text style={label}>{mcp.originalName ? 'Edit MCP server' : 'New MCP server'} · {config.scope}</Text>
      {config.configPath && <Text selectable style={secondary}>{config.configPath}</Text>}
      <Field label="Server name" value={config.name} disabled={busy} change={name => setMcp({ ...mcp, config: { ...config, name } })} />
      <Choices items={['stdio', 'http', 'sse'].map(key => ({ key, name: key.toUpperCase() }))}
        value={config.transport} disabled={busy} select={kind => {
          const transport = kind as 'http' | 'stdio' | 'sse';
          const changed = (transport === 'stdio') !== (config.transport === 'stdio');
          setMcp({ ...mcp, pairs: changed ? '' : mcp.pairs, config: { ...config, transport } });
        }} />
      {config.transport === 'stdio' ? <>
        <Field label="Host command" value={config.command} disabled={busy} change={command => setMcp({ ...mcp, config: { ...config, command } })} />
        <Button title="Choose host command" disabled={busy} onPress={() => setPicking('command')} />
        <Field label="Arguments · one per line" value={mcp.args} multiline disabled={busy} change={args => setMcp({ ...mcp, args })} />
      </> : <Field label="Endpoint URL" value={config.url} disabled={busy} change={url => setMcp({ ...mcp, config: { ...config, url } })} />}
      <Field label={(config.transport === 'stdio' ? 'Environment' : 'Headers') + ' · NAME=value per line'}
        value={mcp.pairs} disabled={busy} multiline change={pairs => setMcp({ ...mcp, pairs })} />
      <View style={styles.row}><Text style={text}>Enabled</Text>
        <Switch accessibilityLabel="Enable MCP server" value={config.enabled} disabled={busy}
          onValueChange={enabled => setMcp({ ...mcp, config: { ...config, enabled } })} /></View>
      <Button title="Save MCP server" disabled={busy} onPress={() => void save(() => api.saveMcp(parseMcp(mcp), mcp.originalName))} />
      <Button title="Cancel" disabled={busy} onPress={() => { setMcp(undefined); setError(''); }} />
      {feedback}
    </> : <>
      <View style={styles.row}><Text style={label}>Global provider settings</Text>
        <Switch accessibilityLabel={'Enable ' + providerLabel(provider)} value={draft.enabled} disabled={busy}
          onValueChange={enabled => setPatch({ ...draft, enabled })} /></View>
      <Field label="Host executable · blank for automatic detection" value={draft.binary} disabled={busy}
        change={binary => setPatch({ ...draft, binary })} />
      <Button title="Browse host files" disabled={busy} onPress={() => setPicking('binary')} />
      {patch ? <>
        <Button title="Save and check executable" disabled={busy} onPress={() => {
          const next = providerSettings(patch.base, provider, patch.enabled, patch.binary);
          void invoke(async () => {
            const effective = await api.saveSettings(patch.base, next);
            queryClient.setQueryData(daemonKeys.settings(profileId), effective);
            setPatch(undefined);
            setResult('Settings saved on the daemon.');
            if (patch.enabled) await probe(effective);
          });
        }} />
        <Button title="Discard changes" disabled={busy} onPress={() => { setPatch(undefined); setError(''); }} />
      </> : <Button title="Check installation and refresh models" disabled={busy} onPress={() => void invoke(() => probe(settings))} />}
      {feedback}
      {!patch && <>
        <Text style={label}>Configuration paths</Text>
        {inspection.isPending && <ActivityIndicator />}
        {inspection.error && <Text accessibilityRole="alert" style={{ color: theme.danger }}>{inspection.error.message}</Text>}
        {snapshot?.configDir && <Text selectable style={secondary}>{snapshot.configDir}</Text>}
        {[...(snapshot?.skillDirs ?? []), ...(snapshot?.mcpConfigPaths ?? [])].map(({ path, scope, exists }, i) =>
          <Pressable key={i + path} accessibilityRole="button" disabled={!exists || busy}
            onPress={() => {
              const isFile = snapshot?.mcpConfigPaths.some(item => item.path === path);
              setFolder(isFile ? path.replace(/[\\/][^\\/]+$/, '') : path);
              setPicking('folder');
            }} style={styles.item}>
            <Text selectable style={text}>{scope} · {path}</Text>
            <Text style={secondary}>{exists ? 'Browse this host folder' : 'Not created'}</Text>
          </Pressable>)}
        <Field label="Filter skills and MCP servers" value={filter} change={value => { setFilter(value); setLimit(24); }} />
        <Text style={label}>Skills · {skills.length}</Text>
        <Button title="New skill" disabled={busy} onPress={() => setSkill({
          path: '', name: '', description: '', body: '', scope: !target.root && provider === 'deepSeek' ? 'crossTool' : scope,
        })} />
        {skills.slice(0, limit).map((item, i) => <View style={styles.item} key={i + item.name}>
          <Text style={text}>{item.name} · {item.source}</Text>
          <Text style={secondary}>{item.description}</Text>
          {item.path && <Text selectable style={secondary}>{item.path}</Text>}
          {item.editable && item.path && <View style={styles.row}>
            <Button title="Edit" disabled={busy} onPress={() => void invoke(async () => setSkill(await api.readSkill(item.path!)))} />
            <Button title="Delete" color={theme.danger} disabled={busy}
              onPress={() => confirmDelete(item.name, item.path!, () => api.removeSkill(item.path!))} />
          </View>}
        </View>)}
        {supportsMcp(provider) && <>
          <Text style={label}>MCP servers · {servers.length}</Text>
          {snapshot?.mcpError && <Text style={{ color: theme.danger }}>{snapshot.mcpError}</Text>}
          <Button title="New MCP server" disabled={busy} onPress={() => setMcp(mcpDraft({
            name: '', scope, transport: 'stdio', args: [], env: [], headers: [], enabled: true,
          }))} />
          {servers.slice(0, limit).map((item, i) => <View style={styles.item} key={i + item.name}>
            <Text style={text}>{item.name} · {item.scope ?? item.source}</Text>
            <Text selectable style={secondary}>{item.configPath ?? item.source}</Text>
            {item.editable && <View style={styles.row}>
              <Button title={item.enabled ? 'Disable' : 'Enable'} disabled={busy} onPress={() => void save(() => api.toggleMcp(item))} />
              <Button title="Edit" disabled={busy || item.transport === 'unknown'}
                onPress={() => void invoke(async () => setMcp(mcpDraft(await api.readMcp(item))))} />
              <Button title="Delete" disabled={busy} color={theme.danger}
                onPress={() => confirmDelete(item.name, item.configPath ?? item.source, () => api.removeMcp(item))} />
            </View>}
          </View>)}
        </>}
        {Math.max(skills.length, servers.length) > limit && <Button title="Load more" onPress={() => setLimit(limit + 24)} />}
      </>}
    </>}
  </>;
}

const styles = StyleSheet.create({
  content: { padding: 18, paddingBottom: 70, gap: 12 },
  title: { fontSize: 17, fontWeight: '600' },
  row: { flexDirection: 'row', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap' },
  field: { minHeight: 44, padding: 10, borderRadius: 10, fontSize: 16 },
  multiline: { minHeight: 112, textAlignVertical: 'top' },
  item: { paddingVertical: 6, gap: 4, minHeight: 44 },
  choice: { minHeight: 44, justifyContent: 'center', paddingHorizontal: 13, borderRadius: 12 },
});
