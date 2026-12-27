import { hostFileOwner, type LauncherClient, type MessageAttachment } from '@launcher/client'
import { readAttachmentImage } from './attachments'

const MAX_IMAGES = 128
const cache = new Map<string, string | null>()
const inflight = new Map<string, Promise<string | null>>()

export function getCachedImageUrl(key: string): string | null | undefined {
  if (!cache.has(key)) return undefined
  const value = cache.get(key) ?? null
  cache.delete(key)
  cache.set(key, value)
  return value
}

export function attachmentCacheKey(
  scopeKey: string,
  attachment: Pick<MessageAttachment, 'blob_reference' | 'path'>,
  serverKey?: string,
): string {
  const prefix = serverKey ? `${serverKey}:` : ''
  return `${prefix}${scopeKey}:${attachment.blob_reference ?? ''}:${attachment.path}`
}

export function activityCacheKey(url: string, serverKey?: string): string {
  const prefix = serverKey ? `${serverKey}:` : ''
  return `${prefix}activity:${url}`
}

export function fetchCachedAttachmentImage(
  client: LauncherClient,
  attachment: MessageAttachment,
  scopeKey: string,
  serverKey = hostFileOwner(client),
): Promise<string | null> {
  const key = attachmentCacheKey(scopeKey, attachment, serverKey)
  const hit = getCachedImageUrl(key)
  if (hit !== undefined) return Promise.resolve(hit)
  const pending = inflight.get(key)
  if (pending) return pending

  const promise = readAttachmentImage(client, attachment)
    .then((url) => {
      putCache(key, url)
      return url
    })
    .catch(() => {
      putCache(key, null)
      return null
    })
    .finally(() => {
      inflight.delete(key)
    })

  inflight.set(key, promise)
  return promise
}

export function fetchCachedActivityImage(
  client: LauncherClient,
  url: string,
  serverKey = hostFileOwner(client),
): Promise<string | null> {
  if (!url.startsWith('launcher-blob:') && !url.startsWith('blob://') && !url.startsWith('attachment://')) {
    return Promise.resolve(url)
  }
  const key = activityCacheKey(url, serverKey)
  const hit = getCachedImageUrl(key)
  if (hit !== undefined) return Promise.resolve(hit)
  const pending = inflight.get(key)
  if (pending) return pending

  const promise = (async () => {
    const reference = url.startsWith('blob://')
      ? `launcher-blob:${url.slice('blob://'.length)}`
      : url.startsWith('attachment://')
        ? url.slice('attachment://'.length)
        : url
    const response = await client.request(
      reference.startsWith('launcher-blob:')
        ? { type: 'readBlob', reference }
        : { type: 'readAttachment', reference, path: reference },
    )
    if (response.type !== 'blobData') return null
    const dataUrl = `data:image/png;base64,${response.bytes}`
    putCache(key, dataUrl)
    return dataUrl
  })()
    .catch(() => {
      putCache(key, null)
      return null
    })
    .finally(() => {
      inflight.delete(key)
    })

  inflight.set(key, promise)
  return promise
}

function putCache(key: string, value: string | null) {
  if (cache.size >= MAX_IMAGES) {
    const oldest = cache.keys().next().value
    if (oldest !== undefined) cache.delete(oldest)
  }
  cache.set(key, value)
}

export function clearImageCache(serverKey?: string) {
  if (!serverKey) {
    cache.clear()
    inflight.clear()
    return
  }
  const prefix = `${serverKey}:`
  for (const key of cache.keys()) {
    if (key.startsWith(prefix)) cache.delete(key)
  }
  for (const key of inflight.keys()) {
    if (key.startsWith(prefix)) inflight.delete(key)
  }
}
