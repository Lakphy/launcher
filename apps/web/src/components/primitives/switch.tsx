import * as stylex from '@stylexjs/stylex'
import { Switch, SwitchThumb } from '@ui-sdk/react/switch'
import { colors, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  track: {
    display: 'inline-flex',
    alignItems: 'center',
    width: 36,
    height: 20,
    padding: 2,
    borderRadius: radii.full,
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: colors.borderStrong,
    backgroundColor: colors.inset,
    cursor: 'pointer',
    flexShrink: 0,
    outline: 'none',
    transitionProperty: 'background-color, border-color, opacity',
    transitionDuration: '160ms',
    transitionTimingFunction: 'cubic-bezier(0.22, 1, 0.36, 1)',
    ':focus-visible': {
      boxShadow: `0 0 0 2px ${colors.accent}`,
    },
    ':disabled': {
      opacity: 0.45,
      cursor: 'not-allowed',
    },
  },
  thumb: {
    display: 'block',
    width: 14,
    height: 14,
    borderRadius: radii.full,
    backgroundColor: colors.textTertiary,
    transitionProperty: 'transform, width, background-color',
    transitionDuration: '180ms',
    transitionTimingFunction: 'cubic-bezier(0.34, 1.56, 0.64, 1)',
  },
})

export function ToggleSwitch({
  checked,
  onCheckedChange,
  disabled,
  'aria-label': ariaLabel,
}: {
  checked: boolean
  onCheckedChange: (checked: boolean) => void
  disabled?: boolean
  'aria-label'?: string
}) {
  return (
    <Switch
      checked={checked}
      onCheckedChange={onCheckedChange}
      disabled={disabled}
      aria-label={ariaLabel}
      {...stylex.props(styles.track)}
    >
      <SwitchThumb {...stylex.props(styles.thumb)} />
    </Switch>
  )
}
