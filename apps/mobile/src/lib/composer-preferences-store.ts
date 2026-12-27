import type { RuntimeMode } from '@launcher/client';
import {
  clearComposerPreferences,
  readComposerPreferences,
  writeComposerPreferences,
  type ComposerPreferences,
} from '@launcher/client/composer-preferences';

/** Mobile-only additions to the shared composer preferences: the New Task
 * page also restores access mode, workspace choice, and project. */
export interface NewTaskExtras {
  runtimeMode: RuntimeMode;
  isolated: boolean;
  projectId: string | null;
}

const EXTRAS_KEY = 'launcher.mobile.new-task.v1';
const DEFAULT_EXTRAS: NewTaskExtras = {
  runtimeMode: 'ask',
  isolated: false,
  projectId: null,
};

const memory = new Map<string, string>();
// Host-sourced model lists, access mode and project selections are session
// state. In particular, never replay an old full-access choice after restart.
const memoryStorage: Pick<Storage, 'getItem' | 'setItem'> = {
  getItem: (key) => memory.get(key) ?? null,
  setItem: (key, value) => { memory.set(key, value); },
};

export function hydratePersistentStorage(): Promise<void> {
  return Promise.resolve();
}

export function persistentStorageSync(): Pick<Storage, 'getItem' | 'setItem'> {
  return memoryStorage;
}

async function storage(): Promise<Pick<Storage, 'getItem' | 'setItem'>> {
  return memoryStorage;
}

export async function loadComposerPreferences(
  serverKey: string,
): Promise<ComposerPreferences> {
  return readComposerPreferences(await storage(), serverKey);
}

export async function saveComposerPreferences(
  serverKey: string,
  preferences: ComposerPreferences,
): Promise<void> {
  writeComposerPreferences(await storage(), serverKey, preferences);
}

export async function loadNewTaskExtras(serverKey: string): Promise<NewTaskExtras> {
  const store = await storage();
  try {
    const entries = JSON.parse(store.getItem(EXTRAS_KEY) ?? '{}') as Record<string, unknown>;
    const value = entries[serverKey];
    if (typeof value !== 'object' || value === null) return { ...DEFAULT_EXTRAS };
    const extras = value as Partial<NewTaskExtras>;
    return {
      runtimeMode: isRuntimeMode(extras.runtimeMode) ? extras.runtimeMode : 'fullAccess',
      isolated: extras.isolated === true,
      projectId: typeof extras.projectId === 'string' ? extras.projectId : null,
    };
  } catch {
    return { ...DEFAULT_EXTRAS };
  }
}

export async function saveNewTaskExtras(
  serverKey: string,
  extras: NewTaskExtras,
): Promise<void> {
  const store = await storage();
  let entries: Record<string, unknown> = {};
  try {
    const parsed = JSON.parse(store.getItem(EXTRAS_KEY) ?? '{}');
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed)) {
      entries = parsed as Record<string, unknown>;
    }
  } catch {
    // Malformed disposable state; replace it.
  }
  entries[serverKey] = extras;
  store.setItem(EXTRAS_KEY, JSON.stringify(entries));
}

export function clearComposerPreferencesFor(serverKey: string): void {
  clearComposerPreferences(memoryStorage, serverKey);
  try {
    const parsed = JSON.parse(memoryStorage.getItem(EXTRAS_KEY) ?? '{}');
    if (typeof parsed === 'object' && parsed !== null && !Array.isArray(parsed) && serverKey in parsed) {
      delete (parsed as Record<string, unknown>)[serverKey];
      memoryStorage.setItem(EXTRAS_KEY, JSON.stringify(parsed));
    }
  } catch {
    // Ignore disposable cache cleanup failures.
  }
}

function isRuntimeMode(value: unknown): value is RuntimeMode {
  return value === 'ask' || value === 'autoAcceptEdits' ||
    value === 'auto' || value === 'fullAccess';
}
