import {
  downloadEntries, uploadEntries, type LauncherClient, type TransferOptions, type UploadEntry,
} from '@launcher/client';
import type { Directory, File, FileHandle } from 'expo-file-system';

type DeviceItem = (Directory | File) & {
  // The Android provider's display name is distinct from its opaque URI.
  readonly launcherDisplayName?: string | null;
  readonly launcherIsSymbolicLink?: boolean;
};

function displayName(entry: DeviceItem) {
  return entry.launcherDisplayName ?? entry.name;
}

function checkActive(options: TransferOptions) {
  if (options.signal?.aborted) throw new Error('Transfer cancelled');
}

export function pickerCancelled(error: unknown) {
  const code = (error as { code?: string } | null)?.code;
  return code === 'ERR_PICKER_CANCELLED' || code === 'ERR_FILE_PICKING_CANCELLED';
}

// Closing a native handle synchronously can wait for its read lock. When
// the SDK cancels first, the outstanding read releases the handle itself.
function deviceReader() {
  let current: FileHandle | undefined;
  let reading = false;
  return {
    open(handle: FileHandle) { current = handle; },
    close() {
      const handle = current;
      current = undefined;
      if (!reading) handle?.close();
    },
    async read(size: number, offset: number, count: number) {
      const handle = current;
      if (!handle || handle.size !== size) throw new Error('Source file changed during upload');
      reading = true;
      try {
        const bytes = await handle.readBytes(count);
        if (current && (handle.size !== size || (offset + count === size && (await handle.readBytes(1)).length))) {
          throw new Error('Source file changed during upload');
        }
        return bytes;
      } finally {
        reading = false;
        if (!current) handle.close();
      }
    },
  };
}

/** A picker can report a stale length, or zero for a provider stream.
 * Require a readable handle with the same size before creating its manifest. */
export async function uploadDeviceFile(
  client: LauncherClient, name: string, expected: number | null | undefined,
  open: () => FileHandle, options: TransferOptions = {},
) {
  const source = deviceReader();
  try {
    return await uploadEntries(client, name, async () => {
      const handle = open();
      source.open(handle);
      const size = handle.size;
      if (size === null || (expected != null && expected !== size)) throw new Error('Cannot verify file size');
      if (size === 0 && (await handle.readBytes(1)).length) throw new Error('Cannot determine file size');
      return [{
        components: [], isDir: false, size, read: (offset, count) => source.read(size, offset, count),
      }];
    }, options);
  } finally {
    source.close();
  }
}

/** Traverse the user-selected grant in memory only. The manifest uses display
 * names, never device URIs. A single read-only handle serves all chunks of a
 * file and is closed on cancellation, RPC failure, or EOF. */
export async function uploadDeviceDirectory(
  client: LauncherClient, root: Directory, open: (file: File) => FileHandle, options: TransferOptions,
) {
  const entries: UploadEntry[] = [];
  const seen = new Set<string>();
  let total = 0;
  const source = deviceReader();
  async function visit(item: DeviceItem, components: string[]) {
    if (entries.length >= 4097 || components.length > 256) throw new Error('Too many folder entries');
    if (entries.length % 32 === 0) await new Promise((resolve) => setTimeout(resolve, 0));
    checkActive(options);
    if (item.launcherIsSymbolicLink || seen.has(item.uri)) {
      throw new Error('Links and repeated directory entries cannot be uploaded.');
    }
    seen.add(item.uri);
    if ('list' in item) {
      entries.push({ components, isDir: true, size: 0 });
      const children = item.list();
      if (children.length + entries.length > 4097) throw new Error('Too many folder entries');
      for (const child of children) await visit(child, [...components, displayName(child)]);
      return;
    }
    const size = item.size;
    if (!Number.isSafeInteger(size) || size < 0) throw new Error('Cannot read file size');
    total += size;
    if (total > 32 * 1024 * 1024) throw new Error('Folder exceeds the 32 MB upload limit');
    // Some providers report zero for inaccessible or unknown-size documents.
    // Never silently replace one of these with an empty file.
    if (size === 0) {
      const probe = open(item);
      try {
        if (probe.size !== 0 || (await probe.readBytes(1)).length) throw new Error('Cannot determine file size');
      } finally { probe.close(); }
    }
    entries.push({
      components, isDir: false, size,
      read: async (offset, count) => {
        if (offset === 0) source.open(open(item));
        const chunk = await source.read(size, offset, count);
        if (offset + count === size) source.close();
        return chunk;
      },
    });
  }
  try {
    return await uploadEntries(client, displayName(root), async () => {
      await visit(root, []);
      return entries;
    }, options);
  } finally {
    source.close();
  }
}

/** No device write occurs until the user has selected an export destination
 * and the entire transfer has finished. Roll back only newly created items. */
export async function downloadToDirectory(
  client: LauncherClient, path: string, parent: Directory, options: TransferOptions,
) {
  const { name, files } = await downloadEntries(client, path, options);
  checkActive(options);
  if (parent.list().some((item) => displayName(item) === name)) {
    throw new Error('That name is already in use. Choose another folder.');
  }
  const directories = new Map([['', parent]]);
  const created: (Directory | File)[] = [];
  try {
    for (const entry of files) {
      if (created.length && created.length % 32 === 0) await new Promise((resolve) => setTimeout(resolve, 0));
      checkActive(options);
      const parts = [name, ...entry.components];
      const dir = directories.get(parts.slice(0, -1).join('/'));
      if (!dir) throw new Error('Invalid folder structure');
      const component = parts.at(-1)!;
      if (entry.isDir) {
        const folder = dir.createDirectory(component);
        created.push(folder);
        directories.set(parts.join('/'), folder);
      } else {
        const file = dir.createFile(component, 'application/octet-stream');
        created.push(file);
        await file.write(entry.bytes);
      }
    }
    checkActive(options);
  } catch (error) {
    for (const item of created.reverse()) {
      try {
        if (!('list' in item) || !item.list().length) item.delete();
      } catch { /* Preserve the original failure if the provider revoked access. */ }
    }
    throw error;
  }
}
