import {
  editPaths, editProjectedText, hasPendingPath, inlineLegacyPaths, mapOffset, pendingPath,
  projectPaths, resolveHostPath, resolvePendingPath, withoutPendingPaths,
  type MessageAttachment, type PathDocument, type TextSelection,
} from '@launcher/client';
import * as Crypto from 'expo-crypto';
import * as DocumentPicker from 'expo-document-picker';
import * as ImagePicker from 'expo-image-picker';
import { useEffect, useMemo, useRef, useState } from 'react';
import { Alert, type TextInputProps } from 'react-native';

import type { ComposerAttachmentSource } from '@/components/composer-add-menu';
import { RemotePathPicker } from '@/components/remote-project-picker';
import { importLocalAttachment, localFileName, type LocalAttachmentFile } from '@/lib/attachments';
import { useDaemon } from '@/lib/daemon-context';
import { useHostDownload } from '@/hooks/use-host-download';
import { pickerCancelled, uploadDeviceDirectory } from '@/lib/device-transfer';

interface Props extends PathDocument {
  target: string;
  workspace?: string | null;
  onEdit: (next: PathDocument) => void;
  onError: (message: string) => void;
}

/** The native editor only handles projected labels. Keep canonical paths,
 * upload identities and selection changes scoped to one draft and client. */
export function usePathComposer({ text, attachments, workspace, target, onEdit, onError }: Props) {
  const { client } = useDaemon();
  const download = useHostDownload(client, target);
  const [picking, setPicking] = useState(false);
  const doc = useMemo(() => inlineLegacyPaths({ text, attachments }, Crypto.randomUUID), [text, attachments]);
  const view = useMemo(() => projectPaths(doc), [doc]);
  const current = useRef(doc);
  current.current = doc;
  const uploads = useRef(new Map<string, AbortController>());
  const generation = client?.generation;
  const owner = useMemo(() => ({ client, generation, target }), [client, generation, target]);
  const activeOwner = useRef<typeof owner | null>(owner);
  activeOwner.current = owner;
  const selection = useRef<TextSelection>({ start: doc.text.length, end: doc.text.length });
  const [forced, force] = useState<TextSelection>();
  useEffect(() => {
    const active = uploads.current;
    activeOwner.current = owner;
    force(undefined);
    setPicking(false);
    // A project switch can carry the previous text, but its upload grant
    // was just revoked. A restored New Task can have the same stale IDs.
    const clean = withoutPendingPaths(current.current);
    if (clean !== current.current) {
      current.current = clean;
      onEdit(clean);
    }
    selection.current = { start: current.current.text.length, end: current.current.text.length };
    return () => {
      if (activeOwner.current === owner) activeOwner.current = null;
      for (const upload of active.values()) upload.abort();
      active.clear();
    };
  }, [owner]);
  function change(next: PathDocument) {
    for (const [id, controller] of uploads.current) {
      if (!next.attachments.some((a) => a.tag?.id === id)) controller.abort();
    }
    current.current = next;
    onEdit(next);
  }
  function report(error: unknown) {
    onError(error instanceof Error ? error.message : String(error));
  }
  function insert(operations: Array<(signal: AbortSignal) => Promise<MessageAttachment>>) {
    if (!operations.length || !client || activeOwner.current !== owner) return;
    const items = operations.map(() => pendingPath(Crypto.randomUUID()));
    const next = editPaths(current.current, selection.current, '', items);
    const end = next.attachments.find((a) => a.tag?.id === items.at(-1)!.tag!.id)!.tag!.end;
    selection.current = { start: end, end };
    change(next);
    const cursor = mapOffset(next, projectPaths(next), end);
    force({ start: cursor, end: cursor });
    operations.forEach(async (operation, index) => {
      const id = items[index]!.tag!.id;
      const task = new AbortController();
      uploads.current.set(id, task);
      try {
        const item = await operation(task.signal);
        if (task.signal.aborted || activeOwner.current !== owner) return;
        const latest = current.current;
        const tag = latest.attachments.find((a) => a.tag?.id === id)?.tag;
        if (!tag) return;
        const updated = resolvePendingPath(latest, id, item);
        const delta = item.path.length - 1;
        if (selection.current.start >= tag.end) selection.current.start += delta;
        if (selection.current.end >= tag.end) selection.current.end += delta;
        change(updated);
        const projected = projectPaths(updated);
        force({
          start: mapOffset(updated, projected, selection.current.start),
          end: mapOffset(updated, projected, selection.current.end, true),
        });
      } catch (error) {
        if (!task.signal.aborted && activeOwner.current === owner) {
          change(resolvePendingPath(current.current, id));
          report(error);
        }
      } finally { uploads.current.delete(id); }
    });
  }
  async function releaseTemporary(file: LocalAttachmentFile) {
    if (!file.temporary) return;
    // Only picker-owned disposable copies. Never remove a selected
    // document or a provider-owned content URI.
    const { File, Paths } = await import('expo-file-system');
    const cache = Paths.cache.uri.replace(/\/?$/, '/');
    if (file.uri.startsWith(cache)) {
      const copy = new File(file.uri);
      if (copy.exists) copy.delete();
    }
  }
  function addFiles(files: LocalAttachmentFile[]) {
    if (!client || activeOwner.current !== owner) {
      void Promise.allSettled(files.map(releaseTemporary));
      return;
    }
    insert(files.map((file) => async (signal) => {
      try {
        return await importLocalAttachment(client, file, { signal });
      } finally {
        await releaseTemporary(file);
      }
    }));
  }
  async function choose(source: ComposerAttachmentSource) {
    try {
      if (source === 'host') { setPicking(true); return; }
      if (source === 'folder') {
        if (!client?.daemonInfo?.capabilities.includes('pathTransfers')) {
          throw new Error('Update this host to upload folders.');
        }
        const { Directory, FileMode } = await import('expo-file-system');
        if (activeOwner.current !== owner) return;
        const directory = await Directory.pickDirectoryAsync();
        insert([(signal) => uploadDeviceDirectory(client, directory, (file) => file.open(FileMode.ReadOnly), { signal })]);
        return;
      }
      if (source === 'files') {
        const result = await DocumentPicker.getDocumentAsync({
          copyToCacheDirectory: false, multiple: true, type: '*/*',
        });
        if (!result.canceled) addFiles(result.assets);
        return;
      }
      if (source === 'camera' && !(await ImagePicker.requestCameraPermissionsAsync()).granted) {
        throw new Error('Camera access is required to take a photo');
      }
      const result = source === 'camera'
        ? await ImagePicker.launchCameraAsync({ mediaTypes: ['images'], quality: 1 })
        : await ImagePicker.launchImageLibraryAsync({ allowsMultipleSelection: true, mediaTypes: ['images'], quality: 1 });
      if (!result.canceled) addFiles(result.assets.map((asset) => ({
        uri: asset.uri,
        name: asset.fileName ?? localFileName(asset.uri, 'Photo.jpg'),
        mimeType: asset.mimeType, size: asset.fileSize, base64: asset.base64, temporary: true,
      })));
    } catch (error) { if (!pickerCancelled(error) && activeOwner.current === owner) report(error); }
  }
  function open(item: MessageAttachment) {
    const tag = doc.attachments.find((a) => a.tag?.id === item.tag?.id)?.tag;
    if (!tag) return;
    Alert.alert(item.name || 'Unfinished upload', item.path || 'Remove this tag and choose a file to retry.', [
      { text: 'Cancel', style: 'cancel' },
      { text: 'Remove', style: 'destructive', onPress: () => {
        if (activeOwner.current !== owner) return;
        const latest = current.current;
        const range = latest.attachments.find((a) => a.tag?.id === tag.id)?.tag;
        if (range) change(editPaths(latest, range, ''));
      } },
      ...(item.path && client ? [{ text: 'Download', onPress: () => {
        if (activeOwner.current === owner) void download.start(item.path).catch(report);
      } }] : []),
    ]);
  }
  return {
    doc, view, choose, pending: hasPendingPath(doc.attachments),
    onChangeText: (value: string) => {
      force(undefined);
      const next = editProjectedText(doc, value, selection.current);
      change(next);
    },
    input: (props: TextInputProps) => ({
      ...props,
      value: view.text,
      pathTags: view.attachments,
      onOpenPath: open,
      onPasteError: onError,
      onPasteFiles: addFiles,
      selection: forced ?? props.selection,
      onSelectionChange: ((event) => {
        const range = event.nativeEvent.selection;
        const start = mapOffset(view, doc, range.start);
        const end = mapOffset(view, doc, range.end, range.start !== range.end);
        selection.current = { start, end };
        const a = mapOffset(doc, view, start);
        const b = mapOffset(doc, view, end);
        force(a !== range.start || b !== range.end ? { start: a, end: b } : undefined);
        props.onSelectionChange?.(event);
      }) satisfies NonNullable<TextInputProps['onSelectionChange']>,
    }),
    picker: <>{download.controls}<RemotePathPicker visible={picking} workspacePath={workspace} mode="attachment"
      onDismiss={() => setPicking(false)}
      onSelect={(path) => {
        setPicking(false);
        if (client) insert([() => resolveHostPath(client, path)]);
      }} /></>,
  };
}
