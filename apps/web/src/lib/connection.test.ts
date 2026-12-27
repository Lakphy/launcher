import { describe, expect, test } from 'vitest'
import {
  daemonScopeKey,
  normalizeDaemonAddress,
  validateConnectionConfig,
} from './connection'

describe('normalizeDaemonAddress', () => {
  test('normalizes host, HTTP, and daemon paths', () => {
    expect(normalizeDaemonAddress('host.example:34123')).toBe(
      'wss://host.example:34123',
    )
    expect(normalizeDaemonAddress('https://launcher.example/v1?token=nope')).toBe(
      'wss://launcher.example',
    )
    expect(() => normalizeDaemonAddress('HTTP://LAUNCHER.EXAMPLE/v1')).toThrow('wss://')
    expect(normalizeDaemonAddress('127.0.0.1:34123')).toBe('ws://127.0.0.1:34123')
  })

  test('retains ports across secure defaults and refuses LAN plaintext', () => {
    expect(normalizeDaemonAddress('localhost:443')).toBe('ws://localhost:443')
    expect(normalizeDaemonAddress('remote.example:80')).toBe('wss://remote.example:80')
    expect(() => normalizeDaemonAddress('ws://192.168.1.8:34123')).toThrow('wss://')
  })

  test('rejects unsupported schemes and credentials', () => {
    expect(() => normalizeDaemonAddress('ftp://launcher.example')).toThrow()
    expect(() => normalizeDaemonAddress('ws://token@launcher.example')).toThrow()
  })

  test('requires a token without putting it in the address', () => {
    expect(() =>
      validateConnectionConfig({ address: 'launcher.example', token: '  ' }),
    ).toThrow('token')
    expect(
      validateConnectionConfig({ address: 'launcher.example', token: 'secret' }),
    ).toEqual({
      address: 'wss://launcher.example',
      token: 'secret',
      remember: false,
    })
  })

  test('preserves serverKey and uses it ahead of address for daemonScopeKey', () => {
    const withKey = validateConnectionConfig({
      address: 'launcher.example',
      token: 'secret',
      serverKey: 'srv-alpha',
    })
    expect(withKey.serverKey).toBe('srv-alpha')
    expect(daemonScopeKey(withKey)).toBe('srv-alpha')
    expect(daemonScopeKey({ address: 'wss://launcher.example' })).toBe(
      'wss://launcher.example',
    )
    expect(daemonScopeKey(null)).toBe('disconnected')
  })
})
