import * as stylex from '@stylexjs/stylex'
import { activeUpdate, type DaemonSettings, type Project, type ServiceController } from '@launcher/client'
import { useEffect, useState, useSyncExternalStore } from 'react'
import { useCopyFeedback } from '@/hooks/use-copy-feedback'
import { FONT_SIZE_OPTIONS, useAppearance, type ThemeChoice } from '@/lib/appearance'
import { daemonScopeKey } from '@/lib/connection'
import { bundledWebUI, useDaemon } from '@/lib/daemon-context'
import { APP_LANGUAGES, languageLabel, useI18n } from '@/lib/i18n'
import { providerKindFromSettingsPage, type SettingsPageId } from '@/lib/router'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { useHostDialogs } from './host-dialogs'
import { LauncherIcon } from './launcher-icon'
import {
  ActionMenu,
  Button,
  IconButton,
  MenuChip,
  Segmented,
  ToggleSwitch,
} from './primitives'
import { ProviderSettingsPage } from './provider-settings-page'
import { QuotaSettings } from './quota-settings'
import { UsageSettings } from './usage-settings'

const pageEnter = stylex.keyframes({
  '0%': { opacity: 0, transform: 'translateY(4px)' },
  '100%': { opacity: 1, transform: 'translateY(0)' },
})

const styles = stylex.create({
  scroll: {
    flex: 1,
    minHeight: 0,
    overflowY: 'auto',
    padding: 28,
    display: 'flex',
    justifyContent: 'center',
  },
  inner: {
    width: '100%',
    maxWidth: 760,
    display: 'flex',
    flexDirection: 'column',
    gap: 18,
    animationName: pageEnter,
    animationDuration: '170ms',
    animationTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    animationFillMode: 'both',
  },
  pageTitle: {
    margin: 0,
    fontSize: fonts.pageTitle,
    lineHeight: fonts.pageTitleLine,
    fontWeight: 600,
    color: colors.text,
  },
  card: {
    borderRadius: radii.lg,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.border,
    backgroundColor: colors.raised,
    overflow: 'hidden',
  },
  row: {
    minHeight: 60,
    paddingBlock: 14,
    paddingInline: 20,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 16,
  },
  rowFirst: {
    borderTopWidth: 0,
  },
  rowLeft: {
    display: 'flex',
    flexDirection: 'column',
    gap: 3,
    minWidth: 0,
  },
  rowTitle: {
    fontSize: fonts.headline,
    lineHeight: fonts.headlineLine,
    fontWeight: 500,
    color: colors.text,
  },
  rowDesc: {
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    color: colors.textTertiary,
  },
  monoValue: {
    fontFamily: fonts.mono,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    wordBreak: 'break-all',
  },
})

export function SettingsView({
  page,
  settings,
  projects,
  activeProjectRoot,
  onSelectPage,
}: {
  page: SettingsPageId
  settings: DaemonSettings | undefined
  projects: Project[]
  activeProjectRoot: string | null
  onSelectPage?: (page: SettingsPageId) => void
}) {
  const { t, language, locale, setLanguage } = useI18n()
  const {
    theme,
    uiFontSize,
    codeFontSize,
    renderMath,
    setTheme,
    setUiFontSize,
    setCodeFontSize,
    setRenderMath,
  } = useAppearance()
  const { client, config, disconnect, forget, reconnect } = useDaemon()
  const urlCopy = useCopyFeedback()
  const tokenCopy = useCopyFeedback()
  const [revealTokenPage, setRevealTokenPage] = useState<SettingsPageId | null>(null)
  const revealToken = page === 'daemon' && revealTokenPage === 'daemon'
  const setRevealToken = (next: boolean | ((prev: boolean) => boolean)) => {
    const resolved = typeof next === 'function' ? next(revealToken) : next
    setRevealTokenPage(resolved ? 'daemon' : null)
  }

  const providerKind = providerKindFromSettingsPage(page)
  if (providerKind) {
    return (
      <ProviderSettingsPage
        key={JSON.stringify([daemonScopeKey(config), client?.generation, providerKind, activeProjectRoot])}
        provider={providerKind}
        settings={settings}
        projects={projects}
        activeProjectRoot={activeProjectRoot}
        onOpenFullUsage={onSelectPage ? () => onSelectPage('usage') : undefined}
        onOpenFullQuota={onSelectPage ? () => onSelectPage('quota') : undefined}
      />
    )
  }

  if (page === 'usage') {
    return <UsageSettings projects={projects} />
  }

  if (page === 'quota') {
    return <QuotaSettings settings={settings} />
  }

  if (page === 'appearance') {
    return (
      <div {...stylex.props(styles.scroll)}>
        <div {...stylex.props(styles.inner)}>
          <div {...stylex.props(styles.card)}>
            <div {...stylex.props(styles.row, styles.rowFirst)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('appearance.theme')}</span>
                <span {...stylex.props(styles.rowDesc)}>{t('appearance.theme_desc')}</span>
              </div>
              <Segmented<ThemeChoice>
                aria-label={t('appearance.theme')}
                value={theme}
                onValueChange={setTheme}
                options={[
                  { value: 'system', label: t('appearance.system') },
                  { value: 'light', label: t('appearance.light') },
                  { value: 'dark', label: t('appearance.dark') },
                ]}
              />
            </div>

            <div {...stylex.props(styles.row)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('appearance.language')}</span>
                <span {...stylex.props(styles.rowDesc)}>{t('appearance.language_desc')}</span>
              </div>
              <ActionMenu
                align="end"
                sections={[
                  {
                    items: APP_LANGUAGES.map((lang) => ({
                      id: lang,
                      label: languageLabel(lang, locale),
                      selected: language === lang,
                      onSelect: () => {
                        setLanguage(lang)
                      },
                    })),
                  },
                ]}
                trigger={
                  <MenuChip outlined>
                    <span>{languageLabel(language, locale)}</span>
                    <LauncherIcon name="chevronDown" size="xs" />
                  </MenuChip>
                }
              />
            </div>

            <div {...stylex.props(styles.row)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('settings.ui_font_size')}</span>
                <span {...stylex.props(styles.rowDesc)}>
                  {t('settings.ui_font_size_description')}
                </span>
              </div>
              <ActionMenu
                align="end"
                sections={[
                  {
                    items: FONT_SIZE_OPTIONS.map((sz) => ({
                      id: String(sz),
                      label: `${sz} px`,
                      selected: uiFontSize === sz,
                      onSelect: () => setUiFontSize(sz),
                    })),
                  },
                ]}
                trigger={
                  <MenuChip outlined>
                    <span>{uiFontSize} px</span>
                    <LauncherIcon name="chevronDown" size="xs" />
                  </MenuChip>
                }
              />
            </div>

            <div {...stylex.props(styles.row)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('settings.code_font_size')}</span>
                <span {...stylex.props(styles.rowDesc)}>
                  {t('settings.code_font_size_description')}
                </span>
              </div>
              <ActionMenu
                align="end"
                sections={[
                  {
                    items: FONT_SIZE_OPTIONS.map((sz) => ({
                      id: String(sz),
                      label: `${sz} px`,
                      selected: codeFontSize === sz,
                      onSelect: () => setCodeFontSize(sz),
                    })),
                  },
                ]}
                trigger={
                  <MenuChip outlined>
                    <span>{codeFontSize} px</span>
                    <LauncherIcon name="chevronDown" size="xs" />
                  </MenuChip>
                }
              />
            </div>
          </div>
        </div>
      </div>
    )
  }

  if (page === 'daemon') {
    return (
      <div {...stylex.props(styles.scroll)}>
        <div {...stylex.props(styles.inner)}>
          {client ? <ServicePanel service={client.service} /> : null}
          <div {...stylex.props(styles.card)}>
            <div {...stylex.props(styles.row, styles.rowFirst)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('web.daemon_url')}</span>
                <span {...stylex.props(styles.monoValue)}>{config?.address ?? '—'}</span>
              </div>
              {config?.address ? (
                <IconButton
                  icon={urlCopy.copied ? 'check' : 'copy'}
                  size="sm"
                  aria-label={t('actions.copy')}
                  onClick={() => void urlCopy.copyText(config.address)}
                />
              ) : null}
            </div>

            {!bundledWebUI && config?.token ? (
              <div {...stylex.props(styles.row)}>
                <div {...stylex.props(styles.rowLeft)}>
                  <span {...stylex.props(styles.rowTitle)}>{t('web.token_label')}</span>
                  <span {...stylex.props(styles.monoValue)}>
                    {revealToken ? config.token : '••••••••••••••••••••••••'}
                  </span>
                </div>
                <div style={{ display: 'inline-flex', gap: 4 }}>
                  <IconButton
                    icon={revealToken ? 'eyeOff' : 'eye'}
                    size="sm"
                    aria-label={revealToken ? t('actions.hide') : t('actions.show')}
                    onClick={() => setRevealToken((v) => !v)}
                  />
                  <IconButton
                    icon={tokenCopy.copied ? 'check' : 'copy'}
                    size="sm"
                    aria-label={t('actions.copy')}
                    onClick={() => void tokenCopy.copyText(config.token)}
                  />
                </div>
              </div>
            ) : null}

            <div {...stylex.props(styles.row)}>
              <div {...stylex.props(styles.rowLeft)}>
                <span {...stylex.props(styles.rowTitle)}>{t('web.session_controls')}</span>
                <span {...stylex.props(styles.rowDesc)}>
                  {bundledWebUI ? t('web.bundled_notice') : t('web.remote_notice')}
                </span>
              </div>
              <div style={{ display: 'inline-flex', gap: 6 }}>
                <Button variant="secondary" size="sm" onClick={() => void reconnect()}>
                  {t('actions.reconnect')}
                </Button>
                <Button variant="destructive" size="sm" onClick={bundledWebUI ? disconnect : forget}>
                  {bundledWebUI ? t('actions.sign_out') : t('actions.disconnect')}
                </Button>
              </div>
            </div>
          </div>
        </div>
      </div>
    )
  }

  return (
    <div {...stylex.props(styles.scroll)}>
      <div {...stylex.props(styles.inner)}>
        <div {...stylex.props(styles.card)}>
          <div {...stylex.props(styles.row, styles.rowFirst)}>
            <div {...stylex.props(styles.rowLeft)}>
              <span {...stylex.props(styles.rowTitle)}>{t('settings.local_first_title')}</span>
              <span {...stylex.props(styles.rowDesc)}>{t('settings.local_first_desc')}</span>
            </div>
          </div>
        </div>

        <div {...stylex.props(styles.card)}>
          <div {...stylex.props(styles.row, styles.rowFirst)}>
            <div {...stylex.props(styles.rowLeft)}>
              <span {...stylex.props(styles.rowTitle)}>{t('settings.render_math')}</span>
              <span {...stylex.props(styles.rowDesc)}>
                {t('settings.render_math_description')}
              </span>
            </div>
            <ToggleSwitch
              checked={renderMath}
              onCheckedChange={setRenderMath}
              aria-label={t('settings.render_math')}
            />
          </div>
        </div>
      </div>
    </div>
  )
}


export function ServicePanel({ service }: { service: ServiceController }) {
  const { t } = useI18n()
  const { askConfirm, dialogs } = useHostDialogs(service)
  const { status, update, error, busy, paused, lastSeenAt } = useSyncExternalStore(service.subscribe, service.snapshot)
  useEffect(() => { void service.refresh() }, [service])
  async function confirmUpdate(mode: 'now' | 'whenIdle') {
    if (!update || !status?.instanceId) return
    const title = mode === 'now' ? t('daemon.service_apply') : t('daemon.service_schedule')
    const confirmed = await askConfirm([
      title, service.address, status.instanceId,
      `Daemon / Manager / CLI · ${status.runningVersion ?? '—'} → ${update.latestEligible}`,
      update.targetDigest, t('daemon.service_confirm'),
    ].join('\n'))
    if (!confirmed) return
    const current = service.snapshot()
    if (current.busy || current.update !== update || current.status?.instanceId !== status.instanceId) return
    void service.apply(mode, update)
  }
  return (
    <div {...stylex.props(styles.card)}>
      {dialogs}
      <div {...stylex.props(styles.row, styles.rowFirst)}>
        <div {...stylex.props(styles.rowLeft)} aria-live="polite">
          <span {...stylex.props(styles.rowTitle)}>{t('daemon.external_title')}</span>
          <span {...stylex.props(styles.rowDesc)}>
            Daemon {status?.runningVersion ?? '—'} · Manager {status?.managerVersion ?? '—'} · CLI {status?.serverCliVersion ?? '—'}
          </span>
          {!status?.runningVersion && status?.lastHealthy && (
            <span {...stylex.props(styles.rowDesc)}>
              Daemon {status.lastHealthy.runningVersion} · {t('daemon.service_last_seen', { time: new Date(status.lastHealthy.checkedAt * 1000).toLocaleString() })}
            </span>
          )}
          {!status?.runningVersion && status?.daemonVersion && (
            <span {...stylex.props(styles.monoValue)}>daemonVersion {status.daemonVersion}</span>
          )}
          <span {...stylex.props(styles.monoValue)}>{status?.instanceId} {status?.buildId}</span>
          <span {...stylex.props(styles.rowDesc)}>
            {update?.updateAvailable === false && t('daemon.service_current')}
            {update?.latestEligible ?? update?.targetVersion} {update?.state} {update?.error}
            {update?.blockers?.map((entry) => ' · ' + entry.kind + ' × ' + (entry.count ?? 1))}
          </span>
          {lastSeenAt && <span {...stylex.props(styles.rowDesc)}>{t('daemon.service_last_seen', { time: new Date(lastSeenAt).toLocaleString() })}</span>}
          {paused && <span>{t('daemon.service_paused')}</span>}
          {error && <span role="alert">{error === 'clientBusy' ? t('daemon.service_busy')
            : error === 'updateSourceUnavailable' ? t('daemon.service_source')
            : error === 'connectionFailed' || error === 'timeout' ? t('daemon.service_unreachable') : error}</span>}
        </div>
      </div>
      <div {...stylex.props(styles.row)}>
        <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
          <Button variant="secondary" size="sm" disabled={busy} onClick={service.refresh}>{t('daemon.service_refresh')}</Button>
          {status?.instanceId && !activeUpdate(update) && (
            <Button variant="secondary" size="sm" disabled={busy} onClick={service.check}>{t('daemon.service_check')}</Button>
          )}
          {update?.latestEligible && update.planId && update.canApplyNow && (
            <Button variant="secondary" size="sm" disabled={busy} onClick={() => void confirmUpdate('now')}>{t('daemon.service_apply')}</Button>
          )}
          {update?.latestEligible && update.planId && update.canSchedule && (
            <Button variant="secondary" size="sm" disabled={busy} onClick={() => void confirmUpdate('whenIdle')}>{t('daemon.service_schedule')}</Button>
          )}
          {activeUpdate(update) && update?.canCancel !== false && (
            <Button variant="secondary" size="sm" disabled={busy} onClick={() => void service.cancel(update?.operationId)}>{t('daemon.service_cancel')}</Button>
          )}
        </div>
      </div>
    </div>
  )
}
