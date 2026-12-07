import * as stylex from '@stylexjs/stylex'
import { Tooltip, TooltipContent, TooltipShortcut, TooltipTrigger } from '@ui-sdk/react/tooltip'
import { isValidElement, type ReactElement, type ReactNode } from 'react'
import { colors, fonts, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  content: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 6,
    paddingBlock: 5,
    paddingInline: 8,
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    color: colors.text,
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    whiteSpace: 'nowrap',
    pointerEvents: 'none',
  },
  shortcut: {
    color: colors.textTertiary,
    fontSize: fonts.caption,
  },
})

export function HintTooltip({
  label,
  shortcut,
  side = 'bottom',
  children,
}: {
  label: string
  shortcut?: string
  side?: 'top' | 'bottom' | 'left' | 'right'
  children: ReactNode
}) {
  return (
    <Tooltip delay={450}>
      <TooltipTrigger
        render={
          isValidElement(children)
            ? (children as ReactElement)
            : (props) => (
                <span {...props} style={{ display: 'inline-flex' }}>
                  {children}
                </span>
              )
        }
      />
      <TooltipContent side={side} sideOffset={6} {...stylex.props(styles.content)}>
        <span>{label}</span>
        {shortcut ? <TooltipShortcut shortcut={shortcut} {...stylex.props(styles.shortcut)} /> : null}
      </TooltipContent>
    </Tooltip>
  )
}
