import type { LauncherClient } from './client'
import type { MessageAttachment, TransferEntry, TransferOperation, TransferResult } from './generated'

export interface TransferOptions {
  signal?: AbortSignal
  progress?: (completed: number, total: number) => void
}
export type UploadEntry = TransferEntry & {
  read?: (offset: number, count: number) => Promise<Uint8Array>
}

const chunkSize = 256 * 1024
const limit = 32 * 1024 * 1024

// A reconnect creates a new transfer namespace even on the same host. Never
// replay a prior chunk, cancellation or final acknowledgement into that lane.
function bindTransfer(client: LauncherClient) {
  const generation = client.generation
  const check = () => {
    if (client.generation !== generation) throw new Error('Connection changed. Select the file again.')
  }
  return async (operation: TransferOperation) => {
    check()
    const response = await client.request({ type: 'transfer', operation })
    check()
    if (response.type !== 'transfer') throw new Error('Unexpected file transfer response')
    return response.result
  }
}

function asAttachment(result: TransferResult): MessageAttachment {
  if (result.type !== 'resolved') throw new Error('Host did not return a completed path')
  return {
    path: result.path, name: result.name, mention: result.path, is_dir: result.isDir,
    is_image: !result.isDir && /\.(?:avif|gif|heic|jpe?g|png|svg|webp)$/iu.test(result.name),
    blob_reference: result.reference,
  }
}

export async function resolveHostPath(client: LauncherClient, path: string) {
  return asAttachment(await bindTransfer(client)({ type: 'resolvePath', path, identity: null }))
}

function encode(bytes: Uint8Array) {
  let data = ''
  for (let i = 0; i < bytes.length; i += 8192) {
    data += String.fromCharCode(...bytes.subarray(i, i + 8192))
  }
  return btoa(data)
}

// Some native runtimes implement aborted but not AbortSignal.throwIfAborted.
function checkAbort(signal?: AbortSignal) {
  if (signal?.aborted) throw new Error('Transfer cancelled')
}

// Browser blobs and native document providers may still be fetching a file
// from the cloud when the user cancels. Release daemon staging immediately
// and consume any late result or rejection without sending another chunk.
function deviceRead(read: Promise<Uint8Array> | undefined, signal?: AbortSignal) {
  if (!signal || !read) return read
  let cancel: () => void
  return new Promise<Uint8Array>((resolve, reject) => {
    cancel = () => reject(new Error('Transfer cancelled'))
    if (signal.aborted) cancel()
    else signal.addEventListener('abort', cancel, { once: true })
    read.then(resolve, reject)
  }).finally(() => signal.removeEventListener('abort', cancel))
}

// A slot covers the whole transfer (including cancellation), not just one
// RPC. Otherwise a large paste can exhaust the daemon's eight open handles
// before any of its chunk writes or finishes get through the request queue.
type TransferPool = { active: number; waiting: Set<() => void> }
const pools = new WeakMap<LauncherClient, TransferPool>()
const parallelTransfers = 4

async function withTransferSlot<T>(client: LauncherClient, { signal }: TransferOptions, run: () => Promise<T>) {
  checkAbort(signal)
  const generation = client.generation
  const pool = pools.get(client) ?? { active: 0, waiting: new Set<() => void>() }
  pools.set(client, pool)
  if (pool.active < parallelTransfers) {
    pool.active++
  } else {
    await new Promise<void>((resolve, reject) => {
      function start() {
        signal?.removeEventListener('abort', cancel)
        resolve()
      }
      function cancel() {
        if (pool.waiting.delete(start)) reject(new Error('Transfer cancelled'))
      }
      pool.waiting.add(start)
      signal?.addEventListener('abort', cancel, { once: true })
    })
  }
  try {
    checkAbort(signal)
    if (client.generation !== generation) throw new Error('Connection changed. Select the file again.')
    return await run()
  } finally {
    const next = pool.waiting.values().next().value
    if (next) {
      pool.waiting.delete(next)
      next()
    } else {
      pool.active--
    }
  }
}

function portableName(name: string) {
  return typeof name === 'string' && name.length > 0
    && !/[. ]$/u.test(name) && !/[\\/:"<>|?*\p{Cc}]/u.test(name)
    && !/^(?:CON|PRN|AUX|NUL|(?:COM|LPT)[0-9¹²³]) *(?:\.|$)/iu.test(name)
}

function checkEntries(name: string, entries: TransferEntry[]) {
  if (!portableName(name)) throw new Error('Invalid file name')
  if (!entries.length || entries.length > 4097) throw new Error('Invalid transfer entry count')
  let total = 0
  const directories = new Set<string>()
  const seen = new Set<string>()
  for (const [index, item] of entries.entries()) {
    const parts = item.components
    if (!Number.isSafeInteger(item.size) || item.size < 0 || typeof item.isDir !== 'boolean' || (item.isDir && item.size) ||
        ((index === 0) !== (parts.length === 0)) || parts.length > 256 ||
        parts.some((part) => !portableName(part)) ||
        (index !== 0 && !directories.has(parts.slice(0, -1).join('/')))) {
      throw new Error('Invalid file transfer entry')
    }
    const path = parts.join('/')
    const key = path.normalize('NFC').toLowerCase()
    if (seen.has(key)) throw new Error('Duplicate transfer path')
    seen.add(key)
    if (item.isDir) directories.add(path)
    total += item.size
    if (total > limit) throw new Error('Attachment exceeds the 32 MB limit')
  }
  return total
}

export function uploadEntries(
  client: LauncherClient, name: string, source: UploadEntry[] | (() => Promise<UploadEntry[]>),
  options: TransferOptions = {},
): Promise<MessageAttachment> {
  return withTransferSlot(client, options, async () => {
    const request = bindTransfer(client)
    const items = typeof source === 'function' ? await source() : source
    return upload(request, name, items, options)
  })
}

async function upload(
  request: ReturnType<typeof bindTransfer>, name: string, items: UploadEntry[], options: TransferOptions,
) {
  const entries = items.map(({ components, isDir, size }) => ({ components, isDir, size }))
  const total = checkEntries(name, entries)
  checkAbort(options.signal)
  const ready = await request({ type: 'beginUpload', name, entries })
  if (ready.type !== 'ready') throw new Error('Cannot start upload')
  const { id } = ready
  let offset = 0
  try {
    for (const item of items) {
      for (let position = 0; position < item.size;) {
        checkAbort(options.signal)
        const length = Math.min(item.size - position, chunkSize)
        const bytes = await deviceRead(item.read?.(position, length), options.signal)
        if (!bytes || bytes.length !== length) throw new Error('Source file changed during upload')
        checkAbort(options.signal)
        const reply = await request({ type: 'writeChunk', id, offset, data: encode(bytes) })
        if (reply.type !== 'progress' || reply.offset !== offset + length || reply.total !== total) {
          throw new Error('Invalid upload acknowledgement')
        }
        position += length
        offset += length
        options.progress?.(offset, total)
      }
    }
    checkAbort(options.signal)
    const attachment = asAttachment(await request({ type: 'finish', id }))
    checkAbort(options.signal)
    return attachment
  } catch (error) {
    await request({ type: 'cancel', id }).catch(() => {})
    throw error
  }
}

export function downloadEntries(client: LauncherClient, path: string, options: TransferOptions = {}) {
  return withTransferSlot(client, options, () => download(client, path, options))
}

async function download(client: LauncherClient, path: string, options: TransferOptions) {
  checkAbort(options.signal)
  const request = bindTransfer(client)
  const ready = await request({ type: 'beginDownload', path })
  if (ready.type !== 'ready') throw new Error('Cannot start download')
  const { id, name, entries } = ready
  let offset = 0
  try {
    const total = checkEntries(name, entries)
    const files = []
    for (const entry of entries) {
      const bytes = new Uint8Array(entry.size)
      for (let written = 0; written < bytes.length;) {
        checkAbort(options.signal)
        const result = await request({ type: 'readChunk', id, offset })
        if (result.type !== 'chunk' || result.offset !== offset) throw new Error('Unexpected download offset')
        if (result.data.length > Math.ceil(chunkSize / 3) * 4) throw new Error('Invalid download length')
        const data = atob(result.data)
        if (!data.length || data.length > Math.min(chunkSize, bytes.length - written)) {
          throw new Error('Invalid download length')
        }
        for (let i = 0; i < data.length; i++) bytes[written++] = data.charCodeAt(i)
        offset += data.length
        options.progress?.(offset, total)
      }
      files.push({ ...entry, bytes })
    }
    checkAbort(options.signal)
    if ((await request({ type: 'finish', id })).type !== 'done') throw new Error('Download incomplete')
    checkAbort(options.signal)
    return { name, files }
  } catch (error) {
    await request({ type: 'cancel', id }).catch(() => {})
    throw error
  }
}
