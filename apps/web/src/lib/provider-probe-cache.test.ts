import { describe, expect, test } from 'vitest'
import type { ProviderProbeResult } from './provider-probe-cache'
import {
  readProviderProbeCache,
  validatedProviderProbe,
  writeProviderProbeCache,
} from './provider-probe-cache'

class MemoryStorage {
  private readonly values = new Map<string, string>()

  getItem(key: string) {
    return this.values.get(key) ?? null
  }

  setItem(key: string, value: string) {
    this.values.set(key, value)
  }
}

const probe: ProviderProbeResult = {
  provider: 'codex',
  installed: true,
  path: '/usr/local/bin/codex',
  models: [{
    id: 'gpt-5',
    name: 'GPT-5',
    is_default: true,
    reasoning_efforts: [],
    service_tiers: [],
    context_windows: [],
  }],
  agent_presets: [],
  version: '1.2.3',
}

describe('provider probe cache', () => {
  test('restores a daemon-scoped model catalog and timestamp', () => {
    const storage = new MemoryStorage()
    writeProviderProbeCache(storage, 'ws://daemon-a', 'codex', null, probe, 10_000)

    expect(readProviderProbeCache(storage, 'ws://daemon-a', 'codex', null, 20_000)).toEqual({
      binaryOverride: null,
      data: probe,
      updatedAt: 10_000,
    })
    expect(readProviderProbeCache(storage, 'ws://daemon-b', 'codex', null, 20_000)).toBeUndefined()
  })

  test('does not reuse a catalog after its binary override changes', () => {
    const storage = new MemoryStorage()
    writeProviderProbeCache(storage, 'ws://daemon-a', 'codex', '/opt/codex', probe, 10_000)

    expect(readProviderProbeCache(storage, 'ws://daemon-a', 'codex', '/other/codex', 20_000)).toBeUndefined()
    expect(readProviderProbeCache(storage, 'ws://daemon-a', 'codex', undefined, 20_000)?.data).toEqual(probe)
  })

  test('requires the daemon to confirm the same instance and catalog generation', async () => {
    const first = { ...probe, instance_id: 'instance-a', catalog_source: 'live' as const }
    const cached = { binaryOverride: null, data: first, updatedAt: 10_000 }
    const current = { ...first, catalog_source: 'cached' as const, version: null }
    expect(await validatedProviderProbe(cached, async () => current, 20_000))
      .toEqual({ ...current, version: probe.version })
    for (const changed of [
      { ...current, instance_id: 'instance-b' },
      { ...current, path: '/new/codex' },
      { ...current, catalog_source: 'builtIn' as const },
      { ...current, instance_id: undefined },
    ]) {
      expect(await validatedProviderProbe(cached, async () => changed, 20_000)).toBeUndefined()
    }
    expect(await validatedProviderProbe({ ...cached, data: probe }, async () => current, 20_000)).toBeUndefined()
  })

  test('ignores expired and malformed cache entries', () => {
    const storage = new MemoryStorage()
    writeProviderProbeCache(storage, 'ws://daemon-a', 'codex', null, probe, 10_000)
    expect(readProviderProbeCache(storage, 'ws://daemon-a', 'codex', null, 31 * 24 * 60 * 60 * 1_000)).toBeUndefined()

    storage.setItem('launcher.provider-probes.v1', '{bad json')
    expect(readProviderProbeCache(storage, 'ws://daemon-a', 'codex')).toBeUndefined()
  })
})
