import * as stylex from '@stylexjs/stylex'
import { useI18n } from '@/lib/i18n'
import { fonts, radii } from '@/styles/tokens.stylex'
import { LauncherIcon } from './launcher-icon'
import { ModalDialog } from './primitives'

const styles = stylex.create({
  stage: {
    position: 'relative',
    width: '100%',
    height: '100%',
    display: 'flex',
    flexDirection: 'column',
    alignItems: 'center',
    justifyContent: 'center',
    gap: 12,
  },
  closeBtn: {
    position: 'fixed',
    top: 20,
    right: 20,
    width: 32,
    height: 32,
    borderRadius: radii.full,
    display: 'inline-flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: {
      default: 'rgba(0, 0, 0, 0.56)',
      ':hover': 'rgba(0, 0, 0, 0.78)',
    },
    color: '#FFFFFF',
    borderWidth: 1,
    borderStyle: 'solid',
    borderColor: 'rgba(255, 255, 255, 0.16)',
    cursor: 'pointer',
    outline: 'none',
    transitionProperty: 'background-color, transform',
    transitionDuration: '130ms',
    transform: {
      default: 'scale(1)',
      ':active': 'scale(0.92)',
    },
  },
  img: {
    maxWidth: '100%',
    maxHeight: 'calc(100dvh - 112px)',
    objectFit: 'contain',
    borderRadius: radii.sm,
  },
  caption: {
    paddingBlock: 5,
    paddingInline: 12,
    borderRadius: radii.full,
    backgroundColor: 'rgba(0, 0, 0, 0.48)',
    color: '#ECECEE',
    fontSize: fonts.subhead,
    lineHeight: fonts.subheadLine,
    maxWidth: '80vw',
    overflow: 'hidden',
    textOverflow: 'ellipsis',
    whiteSpace: 'nowrap',
  },
})

export function ImagePreview({
  image,
  onClose,
}: {
  image: { src: string; alt: string } | null
  onClose: () => void
}) {
  const { t } = useI18n()
  return (
    <ModalDialog open={Boolean(image)} onOpenChange={(open) => { if (!open) onClose() }} media>
      {image ? (
        <div {...stylex.props(styles.stage)} onClick={onClose}>
          <button
            type="button"
            aria-label={t('actions.close')}
            onClick={(e) => {
              e.stopPropagation()
              onClose()
            }}
            {...stylex.props(styles.closeBtn)}
          >
            <LauncherIcon name="x" size="md" />
          </button>
          <img
            src={image.src}
            alt={image.alt}
            onClick={(e) => e.stopPropagation()}
            {...stylex.props(styles.img)}
          />
          {image.alt ? <span {...stylex.props(styles.caption)}>{image.alt}</span> : null}
        </div>
      ) : null}
    </ModalDialog>
  )
}
