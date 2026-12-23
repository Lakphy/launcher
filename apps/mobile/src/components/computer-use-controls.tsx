import {
  authorizeComputer, computerAuthorized, computerTaskSelected, observeComputerAccess, selectComputerTask, supportsComputerUse,
  watchComputer, type AgentSession, type ProviderKind,
} from '@launcher/client';
import { useEffect, useState } from 'react';
import { AppState, Button, Image, Text, TextInput, View } from 'react-native';
import { useTheme } from '@/hooks/use-theme';
import { useDaemon } from '@/lib/daemon-context';
import { useRuntime } from '@/lib/runtime-context';

export function ComputerUseControls({ provider, session, draft }: { provider: ProviderKind; session?: AgentSession; draft?: string }) {
  const { client, connections, phase } = useDaemon();
  const theme = useTheme();
  const key = session?.id ?? draft ?? '';
  const rid = useRuntime().runtimes[key]?.runtimeId;
  const turn = session?.turns.at(-1);
  const [open, setOpen] = useState(false);
  const [granted, setGranted] = useState(false);
  const [enabled, setEnabled] = useState(false);
  const [credential, setCredential] = useState('');
  const [watching, setWatching] = useState(false);
  const [image, setImage] = useState<string>();
  const [error, setError] = useState('');
  const available = phase === 'connected' && client?.daemonInfo?.capabilities.includes('computerUseDev')
    && supportsComputerUse(provider);

  useEffect(() => {
    const sync = () => {
      const authorized = Boolean(client && computerAuthorized(client));
      setGranted(authorized);
      setEnabled(Boolean(client && computerTaskSelected(client, key)));
      if (!authorized) { setWatching(false); setImage(undefined); }
    };
    sync();
    const unsubscribe = client && observeComputerAccess(client, sync);
    setWatching(false);
    setCredential('');
    setError('');
    return () => { unsubscribe?.(); if (client) selectComputerTask(client, key, false); };
  }, [client, connections, key, phase, provider]);

  useEffect(() => {
    setImage(undefined);
    if (!available || !open || !client || !rid || !watching) return;
    const background = AppState.addEventListener('change', state => {
      if (state !== 'active') setWatching(false);
    });
    const stop = watchComputer(client, key, rid, setImage, message => {
      setWatching(false);
      setError(message);
    });
    return () => { background.remove(); stop(); };
  }, [client, key, rid, open, watching, available]);

  if (!available || !client) return null;
  return <View style={{ paddingHorizontal: 10 }}>
    <Button title={open ? 'Close Computer Use' : 'Computer Use'} onPress={() => { setOpen(!open); setWatching(false); }} />
    {open && <>
      {!granted ? <>
        <TextInput style={{ color: theme.text, borderColor: theme.border, borderWidth: 1, padding: 8 }}
          value={credential} onChangeText={setCredential} accessibilityLabel="Host invitation code"
          placeholder="Host invitation code" autoCapitalize="none" autoCorrect={false} secureTextEntry />
        <Button title="Authorize this connection" disabled={!credential.trim()} onPress={() => {
          setCredential('');
          void authorizeComputer(client, credential).then(() => { setGranted(true); setError(''); })
            .catch(cause => setError(String(cause)));
        }}/>
      </> : !rid ? (
        <Button title={enabled ? 'Computer Use enabled for next start' : 'Enable for next start'} onPress={() => {
          selectComputerTask(client, key, !enabled);
        }} />
      ) : <>
        <Button title={watching ? 'Close preview' : 'View host preview'} onPress={() => { setWatching(!watching); setError(''); }} />
        {turn?.status === 'running' && <Button title="Stop Computer Use" color={theme.danger} onPress={() => {
          void client.request({ type: 'stopComputerUse', turnId: turn.id }, key, rid).catch(cause => setError(String(cause)));
        }} />}
      </>}
      {error && <Text accessibilityRole="alert" style={{ color: theme.danger }}>{error}</Text>}
      {watching && (image
        ? <Image accessibilityLabel="Host preview" resizeMode="contain" source={{ uri: image }} style={{ height: 170 }} />
        : <Text style={{color: theme.text}}>Waiting for host preview…</Text>)}
    </>}
  </View>;
}
