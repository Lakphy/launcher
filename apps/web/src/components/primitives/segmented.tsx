import * as stylex from '@stylexjs/stylex'
import {
  SegmentedControl,
  SegmentedControlIndicator,
  SegmentedControlItem,
} from '@ui-sdk/react/segmented-control'
import { colors, fonts, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  root: {
    position: 'relative',
    display: 'inline-flex',
    alignItems: 'center',
    isolation: 'isolate',
    borderRadius: radii.sm,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.surface,
    padding: 1,
    overflow: 'hidden',
    flexShrink: 0,
  },
  item: {
    position: 'relative',
    zIndex: 1,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 5,
    height: 26,
    paddingInline: 11,
    borderRadius: 5,
    color: {
      default: colors.textSecondary,
      ':hover': colors.text,
    },
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    cursor: 'pointer',
    userSelect: 'none',
    whiteSpace: 'nowrap',
    outline: 'none',
    transitionProperty: 'color',
    transitionDuration: '140ms',
    ':focus-visible': {
      boxShadow: `inset 0 0 0 1px ${colors.accent}`,
    },
  },
  compactItem: {
    height: 22,
    paddingInline: 9,
  },
})

export interface SegmentedOption<T extends string> {
  value: T
  label: string
  disabled?: boolean
}

export function Segmented<T extends string>({
  value,
  onValueChange,
  options,
  compact = false,
  'aria-label': ariaLabel,
  xstyle,
}: {
  value: T
  onValueChange: (value: T) => void
  options: readonly SegmentedOption<T>[]
  compact?: boolean
  'aria-label'?: string
  xstyle?: stylex.StyleXStyles
}) {
  return (
    <SegmentedControl
      aria-label={ariaLabel}
      value={value}
      onValueChange={(next) => {
        if (next) onValueChange(next as T)
      }}
      {...stylex.props(styles.root, xstyle)}
    >
      <SegmentedControlIndicator />
      {options.map((option) => (
        <SegmentedControlItem
          key={option.value}
          value={option.value}
          disabled={option.disabled}
          {...stylex.props(styles.item, compact && styles.compactItem)}
        >
          {option.label}
        </SegmentedControlItem>
      ))}
    </SegmentedControl>
  )
}
