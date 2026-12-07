import * as stylex from '@stylexjs/stylex'
import { colors, radii } from '@/styles/tokens.stylex'

const styles = stylex.create({
  waveWrap: {
    display: 'inline-flex',
    alignItems: 'center',
    gap: 3.5,
  },
  waveDot: {
    width: 4.5,
    height: 4.5,
    borderRadius: radii.full,
    backgroundColor: colors.textTertiary,
    animationName: 'launcher-wave-dot',
    animationDuration: '1400ms',
    animationTimingFunction: 'ease-in-out',
    animationIterationCount: 'infinite',
  },
  waveDot2: {
    animationDelay: '250ms',
  },
  waveDot3: {
    animationDelay: '500ms',
  },
  pulseDot: {
    display: 'inline-block',
    width: 5,
    height: 5,
    borderRadius: radii.full,
    backgroundColor: colors.accent,
    flexShrink: 0,
    animationName: 'launcher-pulse-dot',
    animationDuration: '1600ms',
    animationTimingFunction: 'ease-in-out',
    animationIterationCount: 'infinite',
  },
  skeleton: {
    display: 'block',
    borderRadius: radii.xs,
    backgroundColor: colors.overlayStrong,
    animationName: 'launcher-skeleton',
    animationDuration: '1400ms',
    animationTimingFunction: 'ease-in-out',
    animationIterationCount: 'infinite',
  },
  skeletonTall: {
    borderRadius: radii.sm,
  },
})

export function WorkingWaveDots() {
  return (
    <span aria-hidden="true" {...stylex.props(styles.waveWrap)}>
      <span {...stylex.props(styles.waveDot)} />
      <span {...stylex.props(styles.waveDot, styles.waveDot2)} />
      <span {...stylex.props(styles.waveDot, styles.waveDot3)} />
    </span>
  )
}

export function PulseDot({ xstyle }: { xstyle?: stylex.StyleXStyles }) {
  return <span aria-hidden="true" {...stylex.props(styles.pulseDot, xstyle)} />
}

export function Skeleton({
  width = '100%',
  height = 12,
  xstyle,
}: {
  width?: number | string
  height?: number
  xstyle?: stylex.StyleXStyles
}) {
  return (
    <span
      aria-hidden="true"
      {...stylex.props(styles.skeleton, height >= 18 && styles.skeletonTall, xstyle)}
      style={{ width, height }}
    />
  )
}
