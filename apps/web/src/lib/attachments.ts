import { resolveHostPath, uploadEntries, type TransferOptions, MAX_WIRE_MESSAGE_BYTES, type MessageAttachment, type LauncherClient } from '@launcher/client'

const MAX_UPLOAD_BYTES = Math.floor((MAX_WIRE_MESSAGE_BYTES * 3) / 4) - 1024 * 1024

export async function importFiles(
  client: LauncherClient,
  files: File[],
  options?: TransferOptions,
): Promise<MessageAttachment[]> {
  const attachments: MessageAttachment[] = []
  for (const file of files) {
    if (client.daemonInfo?.capabilities.includes('pathTransfers')) {
      const item = await uploadEntries(client, file.name, [{
        isDir: false, components: [], size: file.size,
        read: async (offset, count) => new Uint8Array(await file.slice(offset, offset + count).arrayBuffer()),
      }], options)
      attachments.push(item)
      continue
    }
    if (file.size > MAX_UPLOAD_BYTES) {
      throw new Error(`${file.name} is too large to send to the daemon`)
    }
    const response = await client.request({
      type: 'importAttachment',
      name: file.name,
      upload: {
        kind: 'file',
        data_base64: await fileBase64(file),
      },
    })
    if (response.type !== 'attachmentStored') {
      throw new Error(`Expected attachmentStored, received ${response.type}`)
    }
    attachments.push({
      path: response.attachment.path,
      mention: response.attachment.path,
      name: response.attachment.name,
      is_dir: response.attachment.isDir,
      is_image: file.type.startsWith('image/') || isImageName(file.name),
      blob_reference: response.attachment.reference,
    })
  }
  return attachments
}

export async function importDaemonPathAttachment(
  client: LauncherClient,
  path: string,
): Promise<MessageAttachment> {
  if (client.daemonInfo?.capabilities.includes('pathTransfers')) return resolveHostPath(client, path)
  const response = await client.request({
    type: 'importPathAttachment',
    path,
  })
  if (response.type !== 'attachmentStored') {
    throw new Error(`Expected attachmentStored, received ${response.type}`)
  }
  const mention = response.attachment.isDir && !path.endsWith('/') ? `${path}/` : path
  return {
    path: response.attachment.path,
    mention,
    name: response.attachment.name,
    is_dir: response.attachment.isDir,
    is_image: !response.attachment.isDir && isImageName(response.attachment.name),
    blob_reference: response.attachment.reference,
  }
}

export async function readAttachmentImage(
  client: LauncherClient,
  attachment: MessageAttachment,
): Promise<string> {
  const reference = attachment.blob_reference
  if (!reference) throw new Error('This attachment has no daemon reference')
  const command = reference.startsWith('launcher-blob:')
    ? ({ type: 'readBlob', reference } as const)
    : ({ type: 'readAttachment', reference, path: attachment.path } as const)
  const response = await client.request(command)
  if (response.type !== 'blobData') {
    throw new Error(`Expected blobData, received ${response.type}`)
  }
  return `data:${imageMimeType(attachment.name)};base64,${response.bytes}`
}

function imageMimeType(name: string): string {
  const extension = name.split('.').at(-1)?.toLowerCase()
  return (
    {
      avif: 'image/avif',
      gif: 'image/gif',
      heic: 'image/heic',
      jpeg: 'image/jpeg',
      jpg: 'image/jpeg',
      png: 'image/png',
      svg: 'image/svg+xml',
      webp: 'image/webp',
    }[extension ?? ''] ?? 'application/octet-stream'
  )
}

function fileBase64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const reader = new FileReader()
    reader.onerror = () => reject(reader.error ?? new Error(`Could not read ${file.name}`))
    reader.onload = () => {
      const result = String(reader.result)
      const separator = result.indexOf(',')
      if (separator === -1) reject(new Error(`Could not encode ${file.name}`))
      else resolve(result.slice(separator + 1))
    }
    reader.readAsDataURL(file)
  })
}

function isImageName(name: string): boolean {
  return ['avif', 'gif', 'heic', 'jpeg', 'jpg', 'png', 'svg', 'webp'].includes(
    name.split('.').at(-1)?.toLowerCase() ?? '',
  )
}

type FileSource = Pick<FileSystemFileHandle, 'name' | 'kind' | 'getFile'>
type Folder = { name: string; kind: 'directory'; values(): AsyncIterable<Source> }
type Source = FileSystemDirectoryHandle | Folder | FileSource

/** Some browsers expose pasted folders only through the older Entries API.
 * readEntries is paginated and must be called until an empty page. */
function fromEntry(entry: FileSystemEntry): Source {
  if (entry.isFile) {
    return {
      kind: 'file', name: entry.name,
      getFile: () => new Promise<File>((resolve, reject) => (entry as FileSystemFileEntry).file(resolve, reject)),
    }
  }
  if (!entry.isDirectory) throw new Error('Unsupported pasted item')
  return {
    kind: 'directory', name: entry.name,
    async *values() {
      const reader = (entry as FileSystemDirectoryEntry).createReader()
      while (true) {
        const page = await new Promise<FileSystemEntry[]>((resolve, reject) => reader.readEntries(resolve, reject))
        if (!page.length) return
        for (const child of page) yield fromEntry(child)
      }
    },
  }
}

/** Capture all browser grants synchronously while the paste/drop data store
 * is readable. Never treat a folder's empty File placeholder as its bytes. */
export function clipboardUploads(client: LauncherClient, data: DataTransfer) {
  const capable = client.daemonInfo?.capabilities.includes('pathTransfers')
  const items = Array.from(data.items ?? []).filter((item) => item.kind === 'file')
  if (!items.length) return Array.from(data.files ?? [], (file) =>
    async (options: TransferOptions) => (await importFiles(client, [file], options))[0]!)
  return items.map((item) => {
    const entry = item.webkitGetAsEntry?.()
    const file = item.getAsFile?.()
    const grant = (item as DataTransferItem & {
      getAsFileSystemHandle?: () => Promise<FileSystemDirectoryHandle | FileSystemFileHandle | null>
    }).getAsFileSystemHandle?.()?.catch(() => null)
    return async (options: TransferOptions) => {
      const handle = await grant
      if (capable && handle) return importHandle(client, handle, options)
      if (entry?.isDirectory || handle?.kind === 'directory') {
        if (capable && entry) return importHandle(client, fromEntry(entry), options)
        throw new Error('Update the host before sending a folder.')
      }
      if (!file) throw new Error('File access was denied')
      return (await importFiles(client, [file], options))[0]!
    }
  })
}

export async function pickUploadFolder() {
  const picker = (window as Window & { showDirectoryPicker?: () => Promise<FileSystemDirectoryHandle> }).showDirectoryPicker
  if (!picker) throw new Error('Folder access is unavailable in this browser. Select individual files instead.')
  return picker.call(window)
}

export async function importHandle(
  client: LauncherClient,
  handle: Source,
  options: TransferOptions,
) {
  const entries: import('@launcher/client').UploadEntry[] = []
  let total = 0
  async function visit(node: Source, components: string[]) {
    options.signal?.throwIfAborted()
    if (entries.length >= 4097 || components.length > 256) throw new Error('Too many folder entries')
    if (node.kind === 'directory') {
      entries.push({ isDir: true, components, size: 0 })
      for await (const child of (node as Folder).values()) await visit(child, [...components, child.name])
    } else {
      const source = await node.getFile()
      total += source.size
      if (total > 32 * 1024 * 1024) throw new Error('Folder exceeds the 32 MB upload limit')
      entries.push({
        isDir: false, components, size: source.size,
        read: async (offset, count) => new Uint8Array(await source.slice(offset, offset + count).arrayBuffer()),
      })
    }
  }
  return uploadEntries(client, handle.name, async () => {
    await visit(handle, [])
    return entries
  }, options)
}
