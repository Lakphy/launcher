import { describe, expect, test } from 'vitest'
import { hostFileOwner, type LauncherClient } from '@launcher/client'
import {
  activityCacheKey,
  clearImageCache,
  fetchCachedActivityImage,
  getCachedImageUrl,
} from './image-cache'

function mockClient(storeId: string, bytes: string) {
  let calls = 0
  const client = {
    daemonInfo: { storeId },
    async request() {
      calls += 1
      return { type: 'blobData', bytes }
    },
  } as unknown as LauncherClient
  return { client, get calls() { return calls } }
}

describe('web image cache server isolation', () => {
  test('same activity URL on two servers never collides and clears independently', async () => {
    clearImageCache()
    const a = mockClient('store-a', 'AAAA')
    const b = mockClient('store-b', 'BBBB')
    const [imgA, imgB] = await Promise.all([
      fetchCachedActivityImage(a.client, 'attachment://same.png'),
      fetchCachedActivityImage(b.client, 'attachment://same.png'),
    ])
    expect(a.calls).toBe(1)
    expect(b.calls).toBe(1)
    expect(imgA).toBe('data:image/png;base64,AAAA')
    expect(imgB).toBe('data:image/png;base64,BBBB')

    const ownerA = hostFileOwner(a.client)
    const ownerB = hostFileOwner(b.client)
    clearImageCache(ownerA)
    expect(getCachedImageUrl(activityCacheKey('attachment://same.png', ownerA))).toBeUndefined()
    expect(getCachedImageUrl(activityCacheKey('attachment://same.png', ownerB))).toBe(
      'data:image/png;base64,BBBB',
    )
    clearImageCache()
  })
})
