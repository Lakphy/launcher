import { describe, expect, test } from 'bun:test';

import {
  displayHost,
  isPrivateDaemonAddress,
  normalizeDaemonAddress,
  normalizeDaemonProfile,
  parseDaemonProfiles,
} from './daemon-profile';

describe('daemon profiles', () => {
  test('normalizes host, HTTP aliases, and protocol paths', () => {
    expect(normalizeDaemonAddress('launcher.local:34123')).toBe('wss://launcher.local:34123');
    expect(normalizeDaemonAddress('https://launcher.example.com/v1?old=1')).toBe(
      'wss://launcher.example.com',
    );
  });

  test('rejects unsupported schemes and embedded credentials', () => {
    expect(() => normalizeDaemonAddress('ftp://launcher.local')).toThrow('ws:// or wss://');
    expect(() => normalizeDaemonAddress('ws://user:secret@launcher.local')).toThrow('no credentials');
  });

  test('derives a useful default name without losing timestamps', () => {
    const profile = normalizeDaemonProfile(
      { name: '', address: 'wss://work.example.com', token: 'secret' },
      undefined,
      'daemon-id',
      100,
    );
    expect(profile).toEqual({
      id: 'daemon-id',
      name: 'work.example.com',
      address: 'wss://work.example.com',
      createdAt: 100,
      updatedAt: 100,
      lastConnectedAt: null,
    });
    expect(displayHost('ws://10.0.0.4:34123/v1')).toBe('10.0.0.4:34123');
  });

  test('identifies LAN and tailnet addresses', () => {
    expect(isPrivateDaemonAddress('ws://192.168.1.8:34123')).toBe(true);
    expect(isPrivateDaemonAddress('ws://100.100.12.8:34123')).toBe(true);
    expect(isPrivateDaemonAddress('ws://workstation:34123')).toBe(true);
    expect(isPrivateDaemonAddress('ws://[::1]:34123')).toBe(true);
    expect(isPrivateDaemonAddress('ws://[2001:db8::8]:34123')).toBe(false);
    expect(isPrivateDaemonAddress('wss://launcher.example.com')).toBe(false);
  });

  test('preserves instance identity on reload and refuses silent credential reuse', () => {
    const profile = {
      id: 'one', name: 'Home', address: 'wss://home.local', instanceId: 'instance-one',
      createdAt: 1, updatedAt: 2, lastConnectedAt: 3,
    };
    expect(parseDaemonProfiles([profile])).toEqual([profile]);
    expect(parseDaemonProfiles([{...profile, instanceId: ' ' }])).toEqual([]);
    const changed = {name:'Work',address:'work.local'};
    expect(() => normalizeDaemonProfile(changed, profile, 'one')).toThrow('token');
    const replacement = normalizeDaemonProfile({...changed,token:'new'}, profile, 'two');
    expect(replacement.instanceId).toBeUndefined();
    expect(replacement.lastConnectedAt).toBeNull();
  });

  test('recovers valid profiles from a partially corrupt registry', () => {
    expect(parseDaemonProfiles([
      {
        id: 'one',
        name: 'Home',
        address: 'home.local:34123',
        createdAt: 1,
        updatedAt: 2,
        lastConnectedAt: null,
      },
      { id: 'broken' },
    ])).toEqual([
      {
        id: 'one',
        name: 'Home',
        address: 'wss://home.local:34123',
        createdAt: 1,
        updatedAt: 2,
        lastConnectedAt: null,
      },
    ]);
  });
});
