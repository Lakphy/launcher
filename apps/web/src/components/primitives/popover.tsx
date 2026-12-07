import * as stylex from '@stylexjs/stylex'
import { Popover, PopoverContent, PopoverTrigger } from '@ui-sdk/react/popover'
import { isValidElement, type ReactElement, type ReactNode } from 'react'
import { colors, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  content: {
    borderRadius: radii.md,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.raised,
    color: colors.text,
    outline: 'none',
    overflow: 'hidden',
    maxHeight: 'var(--available-height, 80dvh)',
  },
  radiusLg: {
    borderRadius: radii.lg,
  },
})

export function FloatingPopover({
  open,
  onOpenChange,
  trigger,
  side = 'bottom',
  align = 'start',
  sideOffset = 4,
  radius = 'md',
  xstyle,
  children,
}: {
  open?: boolean
  onOpenChange?: (open: boolean) => void
  trigger: ReactNode
  side?: 'top' | 'bottom' | 'left' | 'right'
  align?: 'start' | 'center' | 'end'
  sideOffset?: number
  radius?: 'md' | 'lg'
  xstyle?: stylex.StyleXStyles
  children: ReactNode
}) {
  return (
    <Popover open={open} onOpenChange={onOpenChange}>
      <PopoverTrigger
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
      <PopoverContent
        side={side}
        align={align}
        sideOffset={sideOffset}
        collisionPadding={8}
        {...stylex.props(styles.content, radius === 'lg' && styles.radiusLg, xstyle)}
      >
        {children}
      </PopoverContent>
    </Popover>
  )
}

export { Popover, PopoverContent, PopoverTrigger }
