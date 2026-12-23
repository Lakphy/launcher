import { expect, test } from 'bun:test';
import type { Directory, File, FileHandle } from 'expo-file-system';
import type { LauncherClient, TransferOperation, TransferResult } from '@launcher/client';
import { downloadToDirectory, uploadDeviceDirectory, uploadDeviceFile } from './device-transfer';

function client(run: (request: TransferOperation) => TransferResult) {
  return {
    request: async ({ operation }: { operation: TransferOperation }) => ({
      type: 'transfer', result: run(operation),
    }),
  } as unknown as LauncherClient;
}
function folder(name: string, children: (Directory | File)[] = []): Directory {
  return { uri: 'content://provider/' + name, name: 'opaque-id', launcherDisplayName: name, list: () => children } as unknown as Directory;
}
function document(name: string, size: number): File {
  return { uri: 'content://provider/' + name, name: 'opaque-id', launcherDisplayName: name, size } as unknown as File;
}
function reader(file: File, close: () => void) {
  let left = file.size;
  return { size: file.size, readBytes: async (size: number) => {
    const count = Math.min(size, left);
    left -= count;
    return new Uint8Array(count);
  }, close } as FileHandle;
}

test('folder upload sends display names and empty entries, never device URIs', async () => {
  const ops: TransferOperation[] = [];
  const root = folder('项目', [folder('empty'), folder('docs', [document('one.txt', 1), document('two.txt', 0)])]);
  let closed = 0;
  const host = client((operation) => {
    ops.push(operation);
    switch (operation.type) {
      case 'beginUpload': return { type: 'ready', name: operation.name, entries: operation.entries, id: 'id' };
      case 'writeChunk': return { type: 'progress', offset: 1, total: 1 };
      case 'finish': return { type: 'resolved', name: '项目', path: '/daemon/项目', isDir: true, reference: 'managed' };
      default: throw new Error(operation.type);
    }
  });
  const result = await uploadDeviceDirectory(host, root, (file) => reader(file, () => closed++), {});
  expect(result.path).toBe('/daemon/项目');
  expect(closed).toBe(2);
  expect(JSON.stringify(ops)).not.toContain('content://');
  expect(ops[0]).toMatchObject({ type: 'beginUpload', name: '项目', entries: [
    { components: [], isDir: true, size: 0 },
    { components: ['empty'], isDir: true, size: 0 },
    { components: ['docs'], isDir: true, size: 0 },
    { components: ['docs', 'one.txt'], isDir: false, size: 1 },
    { components: ['docs', 'two.txt'], isDir: false, size: 0 },
  ] });
});

test('cancelling during directory upload closes the current handle and does not publish', async () => {
  const controller = new AbortController();
  const size = 256 * 1024 + 5;
  const root = folder('data', [document('file', size)]);
  const ops: string[] = [];
  let closed = 0;
  const host = client((operation) => {
    ops.push(operation.type);
    if (operation.type === 'beginUpload') return { type: 'ready', name: 'data', entries: operation.entries, id: 'id' };
    if (operation.type === 'writeChunk') return { type: 'progress', offset: 256 * 1024, total: size };
    return { type: 'done' };
  });
  await expect(uploadDeviceDirectory(host, root, (file) => reader(file, () => closed++), {
    signal: controller.signal, progress: () => controller.abort(),
  })).rejects.toThrow('cancelled');
  expect(ops).toEqual(['beginUpload', 'writeChunk', 'cancel']);
  expect(closed).toBe(1);
});

test('oversized, repeated or linked entries never reach the daemon', async () => {
  const host = client(() => { throw new Error('unexpected transfer'); });
  const open = () => { throw new Error('unexpected read'); };
  await expect(uploadDeviceDirectory(host, folder('data', [document('large', 32 * 1024 * 1024 + 1)]), open, {}))
    .rejects.toThrow('32 MB');
  await expect(uploadDeviceDirectory(host, folder('data', [folder('data')]), open, {})).rejects.toThrow('Links');
  const link = Object.assign(document('link', 1), { launcherIsSymbolicLink: true });
  await expect(uploadDeviceDirectory(host, folder('data', [link]), open, {})).rejects.toThrow('Links');
});

for (const kind of ['file', 'folder']) {
  test(`cancelled ${kind} upload releases daemon staging before the native read lock`, async () => {
    const ops: string[] = [];
    const host = client((op) => {
      ops.push(op.type);
      if (op.type === 'beginUpload') return { type: 'ready', name: op.name, entries: op.entries, id: 'id' };
      return { type: 'done' };
    });
    const controller = new AbortController();
    const started = Promise.withResolvers<void>();
    const pending = Promise.withResolvers<Uint8Array>();
    let closed = 0;
    const open = () => ({
      size: 1, readBytes() { started.resolve(); return pending.promise; }, close() { closed++; },
    } as unknown as FileHandle);
    const options = { signal: controller.signal };
    const upload = kind === 'file'
      ? uploadDeviceFile(host, 'x', 1, open, options)
      : uploadDeviceDirectory(host, folder('d', [document('x', 1)]), open, options);
    await started.promise;
    controller.abort();
    await expect(upload).rejects.toThrow('cancelled');
    expect(ops).toEqual(['beginUpload', 'cancel']);
    expect(closed).toBe(0);
    pending.resolve(new Uint8Array(1));
    await Promise.resolve();
    expect(closed).toBe(1);
  });
}

test('cancelling a device export removes only its own partial file and folder', async () => {
  const controller = new AbortController();
  const removed: string[] = [];
  const original = Object.assign(document('original', 1), { delete: () => removed.push('original') });
  const output = {
    list: () => [],
    createFile: () => ({ write: async () => controller.abort(), delete: () => removed.push('output') }),
    delete: () => removed.push('folder'),
  };
  const parent = { list: () => [original], createDirectory: () => output } as unknown as Directory;
  const host = client((operation) => {
    if (operation.type === 'beginDownload') return { type: 'ready', id: 'id', name: 'new', entries: [
      { components: [], isDir: true, size: 0 },
      { components: ['file'], isDir: false, size: 1 },
    ] };
    if (operation.type === 'readChunk') return { type: 'chunk', offset: 0, data: 'AA==' };
    return { type: 'done' };
  });
  await expect(downloadToDirectory(host, '/host/new', parent, { signal: controller.signal })).rejects.toThrow('cancelled');
  expect(removed).toEqual(['output', 'folder']);
});

test('destination collision checks use the provider display name and preserve the existing file', async () => {
  const parent = folder('data', [document('kept', 4)]);
  const host = client((operation) => operation.type === 'beginDownload'
    ? { type: 'ready', id: 'id', name: 'kept', entries: [{ components: [], isDir: false, size: 0 }] }
    : { type: 'done' });
  await expect(downloadToDirectory(host, '/host/kept', parent, {})).rejects.toThrow('already in use');
});

test('single-file upload verifies declared length and EOF and closes every provider handle', async () => {
  const calls: string[] = [];
  let closed = 0;
  const host = client((op) => {
    calls.push(op.type);
    if (op.type === 'beginUpload') return { type: 'ready', name: op.name, entries: op.entries, id: 'id' };
    return { type: 'done' };
  });
  const stream = (size: number) => ({
    size, readBytes: async (count: number) => new Uint8Array(count), close: () => closed++,
  } as unknown as FileHandle);
  await expect(uploadDeviceFile(host, 'x', 0, () => stream(3))).rejects.toThrow('verify');
  await expect(uploadDeviceFile(host, 'x', 0, () => stream(0))).rejects.toThrow('determine');
  await expect(uploadDeviceFile(host, 'x', 2, () => stream(2))).rejects.toThrow('changed');
  expect(calls).toEqual(['beginUpload', 'cancel']);
  expect(closed).toBe(3);
});
