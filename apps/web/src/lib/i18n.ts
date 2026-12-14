import { useSyncExternalStore } from 'react'
import englishSource from '../../../../locales/app.yml?raw'
import japaneseSource from '../../../../locales/ja.yml?raw'
import simplifiedChineseSource from '../../../../locales/zh-CN.yml?raw'
import {
  APP_LANGUAGES,
  interpolateTranslation,
  normalizeLanguage,
  parseRustI18nCatalog,
  resolveLanguage,
  type AppLanguage,
  type AppLocale,
  type TranslationParams,
} from './i18n-core'

export { APP_LANGUAGES }
export type { AppLanguage, AppLocale }

const LANGUAGE_STORAGE_KEY = 'launcher.language'

const rawSources: Record<AppLocale, string> = {
  en: englishSource,
  'zh-CN': simplifiedChineseSource,
  ja: japaneseSource,
}

const parsedCatalogs: Partial<Record<AppLocale, Record<string, string>>> = {}

function catalogFor(locale: AppLocale): Record<string, string> {
  let catalog = parsedCatalogs[locale]
  if (!catalog) {
    catalog = parseRustI18nCatalog(rawSources[locale], locale)
    parsedCatalogs[locale] = catalog
  }
  return catalog
}

interface LanguageSnapshot {
  language: AppLanguage
  locale: AppLocale
}

const fallbackSnapshot: LanguageSnapshot = { language: 'system', locale: 'en' }
const browserSnapshotInit = readBrowserSnapshot()
let browserSnapshot = browserSnapshotInit
if (typeof document !== 'undefined') {
  document.documentElement.lang = browserSnapshotInit.locale
}
const listeners = new Set<() => void>()

if (typeof window !== 'undefined') {
  window.addEventListener('storage', (event) => {
    if (event.key !== LANGUAGE_STORAGE_KEY) return
    updateBrowserSnapshot(normalizeLanguage(event.newValue))
  })
}

export function useI18n() {
  const snapshot = useSyncExternalStore(subscribe, getBrowserSnapshot, getFallbackSnapshot)
  return {
    ...snapshot,
    setLanguage: setAppLanguage,
    t: (key: string, params?: TranslationParams) => translate(snapshot.locale, key, params),
  }
}

const KEY_ALIASES: Record<string, string> = {
  'actions.back': 'file_picker.back',
  'actions.cancel': 'common.cancel',
  'actions.close': 'common.close',
  'actions.copy': 'common.copy',
  'actions.copy_message': 'common.copy_message',
  'actions.copy_to_composer': 'common.copy_to_composer',
  'actions.disconnect': 'daemon.disconnect',
  'actions.forward': 'file_picker.forward',
  'actions.hide': 'daemon.web_hide_password',
  'actions.next': 'user_input.next',
  'actions.reconnect': 'daemon.reconnect',
  'actions.refresh': 'common.refresh',
  'actions.remove': 'common.remove',
  'actions.rename': 'common.rename',
  'actions.retry': 'common.retry',
  'actions.save': 'common.save',
  'actions.select': 'file_picker.open',
  'actions.select_folder': 'file_picker.open',
  'actions.send': 'common.send',
  'actions.show': 'daemon.web_show_password',
  'actions.show_less': 'transcript.show_fewer_files',
  'actions.stop': 'composer.stop',
  'actions.submit': 'user_input.submit',
  'appearance.dark': 'settings.theme_dark',
  'appearance.language': 'language.title',
  'appearance.language_desc': 'language.description',
  'appearance.light': 'settings.theme_light',
  'appearance.system': 'settings.theme_system',
  'appearance.theme': 'settings.theme',
  'appearance.theme_desc': 'settings.theme_description',
  'branches.search_or_create': 'input.search_branches',
  'commit.action': 'commit.commit',
  'commit.auto_message_hint': 'commit.message_placeholder',
  'commit.message_required': 'commit.agent_unavailable',
  'commit.push_only': 'commit.push',
  'commit.title': 'environment.commit_or_push',
  'composer.attach': 'file_picker.attach',
  'composer.attach_daemon_path': 'composer.attach_daemon_title',
  'composer.choose_model': 'models.choose',
  'composer.context_window': 'models.context_window',
  'composer.placeholder': 'composer.prompt_placeholder',
  'composer.queue_message': 'composer.queue_placeholder',
  'composer.reasoning': 'models.reasoning',
  'composer.service_tier': 'models.service_tier',
  'diff.empty': 'diff.no_changes_description',
  'empty.open_project': 'onboarding.open_project_folder',
  'empty.welcome_desc': 'onboarding.web_description',
  'empty.welcome_title': 'onboarding.open_project_to_begin',
  'files.select_file': 'files.no_project_open_description',
  'find.next': 'find.next_match',
  'find.placeholder': 'input.find',
  'find.previous': 'find.previous_match',
  'goal.placeholder': 'goal.objective_placeholder',
  'header.environment': 'environment.title',
  'models.search_placeholder': 'input.search_models',
  'palette.commands': 'command_palette.commands',
  'palette.no_results': 'command_palette.no_results',
  'palette.open': 'menu.command_palette',
  'palette.pages': 'command_palette.settings',
  'palette.placeholder': 'command_palette.placeholder',
  'palette.provider': 'command_palette.providers',
  'palette.resume_cli': 'command_palette.resume',
  'palette.resume_placeholder': 'command_palette.resume_placeholder',
  'palette.resume_sessions': 'command_palette.sessions',
  'picker.attach_path': 'file_picker.attach_from_daemon',
  'picker.choose_folder': 'file_picker.choose_project_folder',
  'picker.filter_placeholder': 'file_picker.filter_folder',
  'picker.open_file': 'file_picker.open_project',
  'project.none': 'project.no_project_name',
  'project.search': 'input.search_projects',
  'project.unknown': 'sidebar.unknown_project',
  'providers.commands': 'provider_page.section_commands',
  'providers.disabled': 'provider_page.sidebar_disabled',
  'providers.enabled': 'provider_page.toggle_enabled',
  'providers.models': 'provider_page.section_models',
  'providers.not_installed': 'provider_page.sidebar_not_installed',
  'providers.skills': 'provider_page.section_skills',
  'providers.update_cli': 'provider_page.update_cli',
  'quota.no_samples': 'quota.empty',
  'right_panel.background': 'background.title',
  'right_panel.diff_desc': 'right_panel.diff_description',
  'right_panel.files_desc': 'right_panel.files_description',
  'right_panel.new_tab': 'right_panel.add_tab',
  'right_panel.terminal_desc': 'right_panel.terminal_description',
  'settings.local_first_desc': 'settings.local_by_default_web_description',
  'settings.local_first_title': 'settings.local_by_default',
  'settings.title': 'common.settings',
  'shortcuts.focus_composer': 'menu.focus_composer',
  'shortcuts.toggle_right_panel': 'menu.toggle_right_panel',
  'shortcuts.toggle_sidebar': 'menu.toggle_sidebar',
  'sidebar.group_by': 'sidebar.grouping',
  'sidebar.group_project': 'sidebar.grouping_project',
  'sidebar.group_updated': 'sidebar.grouping_updated',
  'sidebar.new_task': 'session.new_task',
  'sidebar.sort_by': 'sidebar.ordering',
  'sidebar.sort_newest': 'sidebar.ordering_newest',
  'sidebar.sort_oldest': 'sidebar.ordering_oldest',
  'transcript.fork_task': 'session.fork_task',
  'transcript.rewind_here': 'session.revert_to_here',
  'transcript.scroll_bottom': 'transcript.scroll_to_bottom',
  'usage.cache_read': 'usage.cached_input',
  'usage.input': 'usage.uncached_input',
  'usage.month': 'usage.monthly',
  'usage.total_cost': 'usage.cost',
  'usage.total_tokens': 'usage.processed_tokens',
  'web.bundled_notice': 'daemon.web_hint',
  'web.bundled_subtitle': 'daemon.web_login_hint',
  'web.connect_action': 'web.connect',
  'web.connect_subtitle': 'web.connect_description',
  'web.daemon_url': 'daemon.websocket_url',
  'web.password_label': 'daemon.web_password',
  'web.password_placeholder': 'daemon.web_password_hint',
  'web.remember_30_days': 'web.remember_login_hint',
  'web.remember_connection': 'web.remember_device',
  'web.remote_notice': 'web.security_warning',
  'web.token_label': 'daemon.token',
}

const WEB_FALLBACKS: Record<AppLocale, Record<string, string>> = {
  en: {
    'actions.removed': 'Removed',
    'actions.saved': 'Saved',
    'actions.sign_out': 'Sign out',
    'branches.created': 'Created branch %{branch}',
    'branches.switched': 'Switched to %{branch}',
    'branches.failed': 'Could not switch branches. Check the branch name and local changes.',
    'files.changed_on_disk': 'File changed on disk. Copy your edits before reloading.',
    'composer.options': 'Options',
    'composer.upload_files': 'Upload files',
    'files.discard_unsaved': 'Discard unsaved changes to this file?',
    'files.saved': 'File saved',
    'find.transcript': 'Find in conversation',
    'palette.transcript_matches': 'Messages',
    'providers.models_refreshed': 'Models refreshed',
    'providers.updated': 'CLI updated',
    'sidebar.no_tasks': 'No tasks yet',
    'usage.cache_write': 'Cache write',
    'web.bundled_title': 'Sign in to Launcher',
    'web.session_controls': 'Session',
  },
  'zh-CN': {
    'actions.removed': '已移除',
    'actions.saved': '已保存',
    'actions.sign_out': '退出登录',
    'branches.created': '已创建分支 %{branch}',
    'branches.switched': '已切换到 %{branch}',
    'branches.failed': '切换分支失败，请检查分支名称和本地改动',
    'files.changed_on_disk': '磁盘文件已变更，请先复制编辑内容再重新打开',
    'composer.options': '选项',
    'composer.upload_files': '上传文件',
    'files.discard_unsaved': '放弃此文件的未保存更改？',
    'files.saved': '文件已保存',
    'find.transcript': '在对话中查找',
    'palette.transcript_matches': '消息匹配',
    'providers.models_refreshed': '模型列表已刷新',
    'providers.updated': 'CLI 已更新',
    'sidebar.no_tasks': '暂无任务',
    'usage.cache_write': '缓存写入',
    'web.bundled_title': '登录 Launcher',
    'web.session_controls': '会话控制',
  },
  ja: {
    'actions.removed': '削除しました',
    'actions.saved': '保存しました',
    'actions.sign_out': 'サインアウト',
    'branches.created': 'ブランチ %{branch} を作成しました',
    'branches.switched': '%{branch} に切り替えました',
    'branches.failed': 'ブランチを切り替えられません。ブランチ名とローカルの変更を確認してください。',
    'files.changed_on_disk': 'ファイルが変更されています。編集内容をコピーしてから開き直してください。',
    'composer.options': 'オプション',
    'composer.upload_files': 'ファイルをアップロード',
    'files.discard_unsaved': 'このファイルの未保存の変更を破棄しますか？',
    'files.saved': 'ファイルを保存しました',
    'find.transcript': '会話内を検索',
    'palette.transcript_matches': 'メッセージ',
    'providers.models_refreshed': 'モデル一覧を更新しました',
    'providers.updated': 'CLI を更新しました',
    'sidebar.no_tasks': 'タスクはまだありません',
    'usage.cache_write': 'キャッシュ書き込み',
    'web.bundled_title': 'Launcher にサインイン',
    'web.session_controls': 'セッション',
  },
}

export function translate(locale: AppLocale, key: string, params?: TranslationParams) {
  const canonical = KEY_ALIASES[key] ?? key
  const value =
    catalogFor(locale)[canonical] ??
    WEB_FALLBACKS[locale][key] ??
    catalogFor('en')[canonical] ??
    WEB_FALLBACKS.en[key] ??
    key
  return interpolateTranslation(value, params)
}

export function backgroundStatusKey(
  status:
    | 'starting'
    | 'running'
    | 'monitoring'
    | 'stopping'
    | 'completed'
    | 'failed'
    | 'stopped'
    | 'lost',
) {
  switch (status) {
    case 'starting':
      return 'background.status.starting'
    case 'running':
      return 'background.status.running'
    case 'monitoring':
      return 'background.status.monitoring'
    case 'stopping':
      return 'background.status.stopping'
    case 'completed':
      return 'background.status.completed'
    case 'failed':
      return 'background.status.failed'
    case 'stopped':
      return 'background.status.stopped'
    case 'lost':
      return 'background.status.lost'
  }
}

export function goalStatusKey(
  status: 'active' | 'paused' | 'blocked' | 'usageLimited' | 'budgetLimited' | 'complete',
) {
  switch (status) {
    case 'active':
      return 'goal.status_active'
    case 'paused':
      return 'goal.status_paused'
    case 'blocked':
      return 'goal.status_stalled'
    case 'usageLimited':
      return 'goal.status_usage_limited'
    case 'budgetLimited':
      return 'goal.status_budget_limited'
    case 'complete':
      return 'goal.status_complete'
  }
}

export function goalChipKey(
  status: 'active' | 'paused' | 'blocked' | 'usageLimited' | 'budgetLimited' | 'complete',
) {
  switch (status) {
    case 'active':
      return 'goal.chip_active'
    case 'paused':
      return 'goal.chip_paused'
    case 'blocked':
      return 'goal.chip_stalled'
    case 'usageLimited':
      return 'goal.chip_usage_limited'
    case 'budgetLimited':
      return 'goal.chip_budget_limited'
    case 'complete':
      return 'goal.chip_complete'
  }
}

export function languageLabel(language: AppLanguage, locale: AppLocale) {
  switch (language) {
    case 'system':
      return translate(locale, 'language.system')
    case 'en':
      return 'English'
    case 'zh-CN':
      return '简体中文'
    case 'ja':
      return '日本語'
  }
}

function subscribe(listener: () => void) {
  listeners.add(listener)
  return () => {
    listeners.delete(listener)
  }
}

function getBrowserSnapshot() {
  return browserSnapshot
}

function getFallbackSnapshot() {
  return fallbackSnapshot
}

function setAppLanguage(language: AppLanguage) {
  if (typeof window !== 'undefined') {
    window.localStorage.setItem(LANGUAGE_STORAGE_KEY, language)
  }
  updateBrowserSnapshot(language)
}

function updateBrowserSnapshot(language: AppLanguage) {
  const locale = resolveLanguage(language, browserLanguages())
  if (browserSnapshot.language === language && browserSnapshot.locale === locale) return
  browserSnapshot = { language, locale }
  if (typeof document !== 'undefined') document.documentElement.lang = locale
  for (const listener of listeners) listener()
}

function readBrowserSnapshot(): LanguageSnapshot {
  if (typeof window === 'undefined') return fallbackSnapshot
  const language = normalizeLanguage(window.localStorage.getItem(LANGUAGE_STORAGE_KEY))
  return { language, locale: resolveLanguage(language, browserLanguages()) }
}

function browserLanguages() {
  if (typeof navigator === 'undefined') return ['en']
  return navigator.languages.length ? navigator.languages : [navigator.language]
}
