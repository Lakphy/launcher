import * as stylex from '@stylexjs/stylex'
import {
  Menu,
  MenuContent,
  MenuContextTrigger,
  MenuGroup,
  MenuGroupLabel,
  MenuItem,
  MenuSeparator,
  MenuTrigger,
} from '@ui-sdk/react/menu'
import { isValidElement, type ReactElement, type ReactNode } from 'react'
import { colors, fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon, type LauncherIconName } from '../launcher-icon'

const styles = stylex.create({
  surface: {
    minWidth: 176,
    maxWidth: 'min(320px, calc(100vw - 16px))',
    maxHeight: 'var(--available-height, 70dvh)',
    overflowY: 'auto',
    paddingBlock: 4,
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    color: colors.text,
    outline: 'none',
  },
  groupLabel: {
    paddingBlock: 4,
    paddingInline: 12,
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    fontWeight: 600,
    color: colors.textTertiary,
    userSelect: 'none',
  },
  item: {
    display: 'flex',
    alignItems: 'center',
    gap: 8,
    minHeight: 26,
    marginInline: 4,
    paddingBlock: 4,
    paddingInline: 8,
    borderRadius: radii.sm,
    fontSize: fonts.body,
    lineHeight: fonts.bodyLine,
    color: colors.textSecondary,
    cursor: 'pointer',
    userSelect: 'none',
    outline: 'none',
    transitionProperty: 'background-color, color',
    transitionDuration: '100ms',
  },
  itemDanger: {
    color: colors.danger,
  },
  itemBody: {
    flex: 1,
    minWidth: 0,
    display: 'flex',
    flexDirection: 'column',
    gap: 1,
  },
  itemLabel: {
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
  itemDesc: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    whiteSpace: 'normal',
  },
  suffix: {
    fontSize: fonts.caption,
    lineHeight: fonts.captionLine,
    color: colors.textTertiary,
    flexShrink: 0,
  },
  check: {
    color: colors.text,
    flexShrink: 0,
  },
  separator: {
    height: 1,
    marginBlock: 4,
    marginInline: 6,
    backgroundColor: colors.border,
  },
})

export interface ActionMenuItem {
  id: string
  label: string
  description?: string
  icon?: LauncherIconName
  suffix?: string
  selected?: boolean
  disabled?: boolean
  destructive?: boolean
  onSelect: () => void
}

export interface ActionMenuSection {
  id?: string
  label?: string
  items: ActionMenuItem[]
}

function MenuItemsBody({ sections }: { sections: ActionMenuSection[] }) {
  const nonEmpty = sections.filter((section) => section.items.length > 0)
  return (
    <>
      {nonEmpty.map((section, sectionIdx) => (
        <MenuGroup key={section.id ?? section.label ?? sectionIdx}>
          {sectionIdx > 0 ? <MenuSeparator {...stylex.props(styles.separator)} /> : null}
          {section.label ? (
            <MenuGroupLabel {...stylex.props(styles.groupLabel)}>{section.label}</MenuGroupLabel>
          ) : null}
          {section.items.map((item) => (
            <MenuItem
              key={item.id}
              value={item.id}
              disabled={item.disabled}
              destructive={item.destructive}
              onSelect={item.onSelect}
              {...stylex.props(styles.item, item.destructive && styles.itemDanger)}
            >
              {item.icon ? <LauncherIcon name={item.icon} size="sm" /> : null}
              <span {...stylex.props(styles.itemBody)}>
                <span {...stylex.props(styles.itemLabel)}>{item.label}</span>
                {item.description ? (
                  <span {...stylex.props(styles.itemDesc)}>{item.description}</span>
                ) : null}
              </span>
              {item.suffix ? <span {...stylex.props(styles.suffix)}>{item.suffix}</span> : null}
              {item.selected ? (
                <LauncherIcon name="check" size="xs" xstyle={styles.check} />
              ) : null}
            </MenuItem>
          ))}
        </MenuGroup>
      ))}
    </>
  )
}

export function ActionMenu({
  trigger,
  sections,
  side = 'bottom',
  align = 'start',
  sideOffset = 4,
  open,
  onOpenChange,
  xstyle,
}: {
  trigger: ReactNode
  sections: ActionMenuSection[]
  side?: 'top' | 'bottom' | 'left' | 'right'
  align?: 'start' | 'center' | 'end'
  sideOffset?: number
  open?: boolean
  onOpenChange?: (open: boolean) => void
  xstyle?: stylex.StyleXStyles
}) {
  return (
    <Menu open={open} onOpenChange={onOpenChange}>
      <MenuTrigger
        render={
          isValidElement(trigger)
            ? (trigger as ReactElement)
            : (props) => (
                <span {...props} style={{ display: 'inline-flex' }}>
                  {trigger}
                </span>
              )
        }
      />
      <MenuContent
        side={side}
        align={align}
        sideOffset={sideOffset}
        collisionPadding={8}
        {...stylex.props(styles.surface, xstyle)}
      >
        <MenuItemsBody sections={sections} />
      </MenuContent>
    </Menu>
  )
}

export function ContextMenuSurface({
  sections,
  disabled = false,
  xstyle,
  children,
}: {
  sections: ActionMenuSection[]
  disabled?: boolean
  xstyle?: stylex.StyleXStyles
  children: ReactNode
}) {
  return (
    <Menu>
      <MenuContextTrigger disabled={disabled} {...stylex.props(xstyle)}>
        {children}
      </MenuContextTrigger>
      <MenuContent collisionPadding={8} {...stylex.props(styles.surface)}>
        <MenuItemsBody sections={sections} />
      </MenuContent>
    </Menu>
  )
}
