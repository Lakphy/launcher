import * as stylex from '@stylexjs/stylex'
import { browseHostDirectory, hostFileOwner } from '@launcher/client'
import { useInfiniteQuery } from '@tanstack/react-query'
import { useMemo, useRef, useState } from 'react'
import { Virtuoso, type VirtuosoHandle } from 'react-virtuoso'
import { daemonScopeKey } from '@/lib/connection'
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

interface PickerProps {
  open: boolean
  onOpenChange: (open: boolean) => void
  mode: 'directory' | 'file' | 'attachment'
  workspacePath?: string | null
  onSelect: (path: string) => void
}

export function DaemonFilePicker(props: PickerProps) {
  const { client, config, connectionCount } = useDaemon()
  const scopeKey = daemonScopeKey(config)
  // Start with the new workspace before the first request on a replacement
  // connection. An effect would first submit the previous host's directory.
  const scope = JSON.stringify([
    scopeKey, hostFileOwner(client), connectionCount, client?.generation, props.mode, props.workspacePath,
  ])
  return (
    <ModalDialog open={props.open} onOpenChange={props.onOpenChange} size="xl" xstyle={styles.dialog}>
      <PickerContents key={scope} {...props} />
    </ModalDialog>
  )
}

function PickerContents({ open, onOpenChange, mode, workspacePath, onSelect }: PickerProps) {
  const { t } = useI18n()
  const { client, config, connectionCount, phase } = useDaemon()
  const [path, setPath] = useState(workspacePath ?? null)
  const [typedPath, setTypedPath] = useState<string | null>(null)
  const [selectedPath, setSelectedPath] = useState<string | null>(null)
  const [filter, setFilter] = useState('')
  const [hidden, setHidden] = useState(false)
  const list = useRef<VirtuosoHandle>(null)
  const rows = useRef(new Map<number, HTMLButtonElement>())
  const pendingFocus = useRef<number | null>(null)
  const [cursor, setCursor] = useState(0)
  // Dialog content stays mounted through its exit animation. Keep the last
  // listing visible while stopping requests and selection on close.
  const connected = !!client && phase === 'connected'
  const active = open && connected
  const generation = client?.generation
  const owner = hostFileOwner(client)
  const pages = useInfiniteQuery({
    queryKey: ['daemon', daemonScopeKey(config), 'directory-page', owner, connectionCount, generation, path, mode, filter, hidden],
    queryFn: ({ pageParam }) => browseHostDirectory(client!, path, filter, hidden, mode === 'directory', pageParam),
    initialPageParam: null as string | null,
    getNextPageParam: (page) => page.next_cursor,
    enabled: active,
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
  })
  const directory = connected ? pages.data?.pages[0] : undefined
  const draft = typedPath ?? directory?.path ?? path ?? ''
  const entries = useMemo(() => pages.data?.pages.flatMap((page) => page.entries) ?? [], [pages.data])
  const selected = entries.find((entry) => entry.absolutePath === selectedPath)
  const target = directory && !pages.isError
    ? selected && (!selected.isDir || mode !== 'file') ? selected.absolutePath : mode !== 'file' ? directory.path : null
    : null

  function resetSelection() {
    pendingFocus.current = null
    setCursor(0)
    setSelectedPath(null)
  }

  function focusEntry(index: number) {
    if (entries.length === 0) return
    const next = Math.max(0, Math.min(index, entries.length - 1))
    setCursor(next)
    const node = rows.current.get(next)
    if (node) node.focus()
    else {
      pendingFocus.current = next
      list.current?.scrollToIndex({ index: next, align: 'center' })
    }
  }

  function navigateTo(nextPath: string | null) {
    if (!active) return
    resetSelection()
    setFilter('')
    setTypedPath(null)
    if (nextPath === path && !filter) void pages.refetch()
    setPath(nextPath)
  }

  const title =
    mode === 'directory'
      ? t('picker.choose_folder')
      : mode === 'attachment'
        ? t('picker.attach_path')
        : t('file_picker.show_files')

  function confirmSelection(value = target) {
    if (!value || !active || !client?.connected || client.generation !== generation || owner !== hostFileOwner(client) || pages.isError || draft !== directory?.path) return
    onSelect(value)
    onOpenChange(false)
  }

  return (
    <>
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
          aria-label={t('file_picker.path')}
          value={draft}
          onChange={(e) => setTypedPath(e.target.value)}
          onKeyDown={(e) => { if (e.key === 'Enter') navigateTo(draft.trim() ? draft : null) }}
          xstyle={styles.flex1}
        />
        <Button size="sm" disabled={!active} onClick={() => navigateTo(draft.trim() ? draft : null)}>{t('file_picker.go')}</Button>
      </div>
      <div {...stylex.props(styles.toolbar)}>
        <TextField
          size="compact"
          leadingIcon="search"
          aria-label={t('picker.filter_placeholder')}
          value={filter}
          onKeyDown={(event) => {
            if (event.key === 'ArrowDown' || event.key === 'Enter') {
              event.preventDefault()
              focusEntry(0)
            }
          }}
          onChange={(e) => { resetSelection(); setFilter(e.target.value) }}
          placeholder={t('picker.filter_placeholder')}
          xstyle={styles.flex1}
        />
        <label {...stylex.props(styles.locBtn)}>
          <input type="checkbox" checked={hidden} onChange={(e) => {
            resetSelection()
            setHidden(e.target.checked)
          }} />
          {t('file_picker.hidden')}
        </label>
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
            disabled={!directory?.filesystem_root}
            onClick={() => navigateTo(directory?.filesystem_root ?? null)}
            {...stylex.props(styles.locBtn)}
          >
            <LauncherIcon name="server" size="sm" />
            <span>{t('file_picker.file_system')}</span>
          </button>
        </div>

        <div {...stylex.props(styles.listPane)}>
          {!connected || pages.error ? (
            <div role="alert" style={{ padding: 12 }}>
              {pages.error?.message ?? t('file_picker.daemon_disconnected')}
              <Button size="sm" disabled={!active} onClick={() => void pages.refetch()}>
                {t('file_picker.refresh')}
              </Button>
            </div>
          ) : pages.isPending ? (
            <div style={{ padding: 20, textAlign: 'center', fontSize: 12 }}>
              <LauncherIcon name="loaderCircle" size="sm" spin />
            </div>
          ) : (
            <Virtuoso
              ref={list}
              key={JSON.stringify([path, filter, hidden])}
              style={{ flex: 1 }}
              endReached={() => {
                if (active && pages.hasNextPage && !pages.isFetching) void pages.fetchNextPage()
              }}
              components={{ Footer: () => pages.hasNextPage ?
                <Button size="sm" disabled={!active || pages.isFetching} onClick={() => void pages.fetchNextPage()}>
                  {t('file_picker.more')}
                </Button> : null,
                EmptyPlaceholder: () => <div style={{ padding: 12 }}>{t('file_picker.no_matching_items')}</div>,
              }}
              data={entries}
              itemContent={(index, entry) => {
                const isSelected = selectedPath === entry.absolutePath
                return (
                  <button
                    type="button"
                    ref={(node) => {
                      if (!node) { rows.current.delete(index); return }
                      rows.current.set(index, node)
                      if (pendingFocus.current === index) {
                        pendingFocus.current = null
                        node.focus()
                      }
                    }}
                    tabIndex={index === Math.min(cursor, entries.length - 1) ? 0 : -1}
                    onFocus={() => setCursor(index)}
                    aria-pressed={isSelected}
                    onClick={() => entry.isDir ? navigateTo(entry.absolutePath) : setSelectedPath(entry.absolutePath)}
                    onDoubleClick={() => { if (!entry.isDir) confirmSelection(entry.absolutePath) }}
                    onKeyDown={(event) => {
                      if (event.key === 'ArrowUp' || event.key === 'ArrowDown' ||
                          event.key === 'Home' || event.key === 'End') {
                        event.preventDefault()
                        focusEntry(event.key === 'Home' ? 0 : event.key === 'End' ? entries.length - 1
                          : index + (event.key === 'ArrowDown' ? 1 : -1))
                      } else if (event.key === 'ArrowLeft' && directory?.parent) {
                        event.preventDefault()
                        navigateTo(directory.parent)
                      } else if (entry.isDir && event.key === 'ArrowRight') {
                        event.preventDefault()
                        navigateTo(entry.absolutePath)
                      } else if (!entry.isDir && event.key === 'Enter') {
                        event.preventDefault()
                        confirmSelection(entry.absolutePath)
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
            disabled={!active || !target || draft !== directory?.path}
            onClick={() => confirmSelection()}
          >
            {mode === 'directory' ? t('actions.select_folder') : t('actions.select')}
          </Button>
        </div>
      </div>
    </>
  )
}
