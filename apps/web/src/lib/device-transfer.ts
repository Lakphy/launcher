import { downloadEntries, type LauncherClient } from '@launcher/client'
import { toast } from '@ui-sdk/react/toast'

type DirectoryHandle = FileSystemDirectoryHandle & {
  removeEntry(name: string): Promise<void>
}
type Download = Awaited<ReturnType<typeof downloadEntries>>

async function requireUnused(parent: FileSystemDirectoryHandle, name: string) {
  try {
    await parent.getDirectoryHandle(name)
  } catch (error) {
    if (error instanceof DOMException && error.name === 'NotFoundError') return
    if (!(error instanceof DOMException && error.name === 'TypeMismatchError')) throw error
  }
  throw new Error('That name is already in use. Choose another destination.')
}

/** Never delete recursively on rollback. Another app may have added a file
 * inside the new folder or replaced a partially saved entry. */
async function saveFolder(parent: DirectoryHandle, { name, files }: Download, signal: AbortSignal) {
  const created: Array<[DirectoryHandle, string, FileSystemFileHandle | FileSystemDirectoryHandle]> = []
  const directories = new Map<string, DirectoryHandle>([['', parent]])
  try {
    for (const entry of files) {
      signal.throwIfAborted()
      const parts = [name, ...entry.components]
      const directory = directories.get(parts.slice(0, -1).join('/'))
      if (!directory) throw new Error('Invalid folder structure')
      const part = parts.at(-1)!
      await requireUnused(directory, part)
      signal.throwIfAborted()
      if (entry.isDir) {
        const folder = await directory.getDirectoryHandle(part, { create: true })
        created.push([directory, part, folder])
        directories.set(parts.join('/'), folder)
      } else {
        const file = await directory.getFileHandle(part, { create: true })
        created.push([directory, part, file])
        const sink = await file.createWritable()
        try {
          signal.throwIfAborted()
          await sink.write(entry.bytes)
          signal.throwIfAborted()
          await sink.close()
        } catch (error) {
          await sink.abort().catch(() => {})
          throw error
        }
      }
    }
    signal.throwIfAborted()
  } catch (error) {
    for (const [directory, part, handle] of created.reverse()) {
      try {
        const current = handle.kind === 'directory'
          ? await directory.getDirectoryHandle(part)
          : await directory.getFileHandle(part)
        if (await handle.isSameEntry(current)) await directory.removeEntry(part)
      } catch { /* Access revoked, missing, or a directory is no longer empty. */ }
    }
    throw error
  }
}

/** Pick the device folder directly from the click. Waiting for the remote
 * snapshot first can consume the browser's transient user activation. */
export async function downloadHostPath(client: LauncherClient, path: string, isDir = false): Promise<void> {
  const generation = client.generation
  let parent: DirectoryHandle | undefined
  if (isDir) {
    const picker = (window as Window & {
      showDirectoryPicker?: (options: { mode: 'readwrite' }) => Promise<DirectoryHandle>
    }).showDirectoryPicker
    if (!picker) throw new Error('This browser cannot save folders. Download individual files instead.')
    try {
      parent = await picker.call(window, { mode: 'readwrite' })
    } catch (error) {
      if (error instanceof DOMException && error.name === 'AbortError') return
      throw error
    }
    if (generation !== client.generation) throw new Error('Connection changed. Select the folder again.')
  }
  const controller = new AbortController()
  const id = toast.loading(`Downloading ${path.split(/[\\/]/u).at(-1)}`, {
    dismissible: false,
    action: { label: 'Cancel', onAction: () => controller.abort() },
  })
  try {
    const transfer = await downloadEntries(client, path, { signal: controller.signal })
    const file = transfer.files[0]!
    if (file.isDir !== isDir) throw new Error('The host path changed. Select it again.')
    if (parent) return await saveFolder(parent, transfer, controller.signal)
    const url = URL.createObjectURL(new Blob([file.bytes]))
    const link = document.createElement('a')
    link.href = url
    link.download = transfer.name
    link.click()
    setTimeout(() => URL.revokeObjectURL(url), 60_000)
  } catch (error) {
    if (!controller.signal.aborted) throw error
  } finally {
    toast.dismiss(id)
  }
}
