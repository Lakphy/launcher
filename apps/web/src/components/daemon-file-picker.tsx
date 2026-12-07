import * as stylex from '@stylexjs/stylex'
import { toast } from '@ui-sdk/react/toast'
import { useCallback, useEffect, useMemo, useState } from 'react'
import { Virtuoso } from 'react-virtuoso'
import { browseDaemonDirectory, type DaemonDirectory } from '@/lib/daemon-api'
import { useDaemon } from '@/lib/daemon-context'
import { useI18n } from '@/lib/i18n'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { FileTypeIcon, LauncherIcon } from './launcher-icon'
import { Button, IconButton, ModalDialog, ModalTitle, TextField } from './primitives'

const styles = stylex.create({
  dialog: {
    height: 'min(520px, calc(100dvh - 32px))',
  },
  header: {
    height: 44,
    paddingInline: 14,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    flexShrink: 0,
  },
  toolbar: {
    paddingBlock: 8,
    paddingInline: 12,
    borderBottomWidth: 1,
    borderBottomStyle: 'solid',
    borderBottomColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    flexShrink: 0,
  },
  body: {
    flex: 1,
    minHeight: 0,
    display: 'flex',
  },
  locations: {
    width: 148,
    flexShrink: 0,
    borderRightWidth: 1,
    borderRightStyle: 'solid',
    borderRightColor: colors.border,
    backgroundColor: colors.inset,
    padding: 6,
    display: 'flex',
    flexDirection: 'column',
    gap: 2,
  },
  locBtn: {
    height: 28,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 6,
    fontSize: fonts.subhead,
    color: colors.textSecondary,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    textAlign: 'left',
    transitionProperty: 'background-color, color',
    transitionDuration: '110ms',
  },
  listPane: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
  },
  entryRow: {
    height: 30,
    marginInline: 6,
    paddingInline: 8,
    borderRadius: radii.sm,
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    fontSize: fonts.body,
    color: colors.text,
    backgroundColor: {
      default: 'transparent',
      ':hover': colors.overlay,
    },
    cursor: 'pointer',
    width: 'calc(100% - 12px)',
    textAlign: 'left',
    transitionProperty: 'background-color',
    transitionDuration: '100ms',
  },
  entrySelected: {
    backgroundColor: colors.overlayStrong,
  },
  entryName: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  footer: {
    height: 46,
    paddingInline: 14,
    borderTopWidth: 1,
    borderTopStyle: 'solid',
    borderTopColor: colors.border,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: 8,
    flexShrink: 0,
  },
  flex1: {
    flex: 1,
  },
  pathPreview: {
    flex: 1,
    minWidth: 0,
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
    fontFamily: fonts.mono,
    fontSize: fonts.caption,
    color: colors.textTertiary,
  },
})

export function DaemonFilePicker({
  open,
  onOpenChange,
  mode,
  workspacePath,
  onSelect,
}: {
  open: boolean
  onOpenChange: (open: boolean) => void
  mode: 'directory' | 'file' | 'attachment'
  workspacePath?: string | null
  onSelect: (path: string) => void
}) {
  const { t } = useI18n()
  const { client } = useDaemon()
  const workspaceBase = workspacePath ?? null
  const [directory, setDirectory] = useState<DaemonDirectory | null>(null)
  const [navState, setNavState] = useState<{ base: string | null; path: string | null }>({
    base: workspaceBase,
    path: workspaceBase,
  })
  const currentPath = navState.base === workspaceBase ? navState.path : workspaceBase
  const setCurrentPath = useCallback(
    (path: string | null) => setNavState({ base: workspaceBase, path }),
    [workspaceBase],
  )
  const [loadedKey, setLoadedKey] = useState<string | null>(null)
  const [selectedPath, setSelectedPath] = useState<string | null>(null)
  const [filter, setFilter] = useState('')
  const requestKey = open ? (currentPath ?? '__HOME__') : null
  const loading = Boolean(open && client && loadedKey !== requestKey)

  function navigateTo(nextPath: string | null) {
    setSelectedPath(null)
    setFilter('')
    setCurrentPath(nextPath)
  }

  useEffect(() => {
    if (!open || !client) return
    let cancelled = false
    const key = currentPath ?? '__HOME__'
    void browseDaemonDirectory(client, currentPath)
      .then((dir) => {
        if (cancelled) return
        setDirectory(dir)
        setCurrentPath(dir.path)
        setLoadedKey(dir.path)
      })
      .catch((cause) => {
        if (cancelled) return
        setLoadedKey(key)
        toast.error(cause instanceof Error ? cause.message : String(cause))
      })
    return () => {
      cancelled = true
    }
  }, [open, client, currentPath, setCurrentPath])

  const entries = useMemo(() => {
    const q = filter.trim().toLowerCase()
    const raw = directory?.entries ?? []
    return raw.filter((entry) => {
      if (mode === 'directory' && !entry.isDir) return false
      if (q && !entry.name.toLowerCase().includes(q)) return false
      return true
    })
  }, [directory, filter, mode])

  const title =
    mode === 'directory'
      ? t('picker.choose_folder')
      : mode === 'attachment'
        ? t('picker.attach_path')
        : t('picker.open_file')

  function confirmSelection() {
    const target = selectedPath ?? (mode === 'directory' ? directory?.path ?? null : null)
    if (!target) return
    onSelect(target)
    onOpenChange(false)
  }

  return (
    <ModalDialog open={open} onOpenChange={onOpenChange} size="xl" xstyle={styles.dialog}>
      <div {...stylex.props(styles.header)}>
        <ModalTitle>{title}</ModalTitle>
        <IconButton icon="x" size="sm" aria-label={t('actions.close')} onClick={() => onOpenChange(false)} />
      </div>

      <div {...stylex.props(styles.toolbar)}>
        <IconButton
          icon="arrowUp"
          size="sm"
          disabled={!directory?.parent}
          aria-label={t('file_picker.enclosing_folder')}
          onClick={() => directory?.parent && navigateTo(directory.parent)}
        />
        <TextField
          size="compact"
          leadingIcon="search"
          value={filter}
          onChange={(e) => setFilter(e.target.value)}
          placeholder={t('picker.filter_placeholder')}
          xstyle={styles.flex1}
        />
      </div>

      <div {...stylex.props(styles.body)}>
        <div {...stylex.props(styles.locations)}>
          {workspacePath ? (
            <button
              type="button"
              onClick={() => navigateTo(workspacePath)}
              {...stylex.props(styles.locBtn)}
            >
              <LauncherIcon name="folderOpen" size="sm" />
              <span>{t('workspace.workspace')}</span>
            </button>
          ) : null}
          <button
            type="button"
            onClick={() => navigateTo(null)}
            {...stylex.props(styles.locBtn)}
          >
            <LauncherIcon name="laptop" size="sm" />
            <span>{t('file_picker.home')}</span>
          </button>
          <button
            type="button"
            onClick={() => navigateTo('/')}
            {...stylex.props(styles.locBtn)}
          >
            <LauncherIcon name="server" size="sm" />
            <span>/</span>
          </button>
        </div>

        <div {...stylex.props(styles.listPane)}>
          {loading ? (
            <div style={{ padding: 20, textAlign: 'center', fontSize: 12 }}>
              <LauncherIcon name="loaderCircle" size="sm" spin />
            </div>
          ) : (
            <Virtuoso
              style={{ flex: 1 }}
              data={entries}
              itemContent={(_idx, entry) => {
                const isSelected = selectedPath === entry.absolutePath
                return (
                  <button
                    type="button"
                    onClick={() => setSelectedPath(entry.absolutePath)}
                    onDoubleClick={() => {
                      if (entry.isDir) {
                        navigateTo(entry.absolutePath)
                      } else if (mode !== 'directory') {
                        onSelect(entry.absolutePath)
                        onOpenChange(false)
                      }
                    }}
                    {...stylex.props(styles.entryRow, isSelected && styles.entrySelected)}
                  >
                    {entry.isDir ? (
                      <LauncherIcon name="folder" size="sm" />
                    ) : (
                      <FileTypeIcon path={entry.name} size="sm" />
                    )}
                    <span {...stylex.props(styles.entryName)}>{entry.name}</span>
                  </button>
                )
              }}
            />
          )}
        </div>
      </div>

      <div {...stylex.props(styles.footer)}>
        <span {...stylex.props(styles.pathPreview)}>
          {selectedPath ?? directory?.path ?? ''}
        </span>
        <div style={{ display: 'inline-flex', gap: 6 }}>
          <Button variant="ghost" size="sm" onClick={() => onOpenChange(false)}>
            {t('actions.cancel')}
          </Button>
          <Button
            variant="primary"
            size="sm"
            disabled={!selectedPath && mode !== 'directory'}
            onClick={confirmSelection}
          >
            {mode === 'directory' ? t('actions.select_folder') : t('actions.select')}
          </Button>
        </div>
      </div>
    </ModalDialog>
  )
}
