import { ReactNode, useId, useLayoutEffect, useRef } from 'react'
import { X } from 'lucide-react'

interface Props {
  open: boolean
  onClose: () => void
  title: string
  children: ReactNode
  maxWidth?: string
}

export default function Dialog({ open, ...props }: Readonly<Props>) {
  return open ? <OpenDialog {...props} /> : null
}

/**
 * A native modal dialog: the browser keeps the focus inside, makes the page
 * behind it inert, and gives the focus back when the dialog closes.
 */
function OpenDialog({
  onClose,
  title,
  children,
  maxWidth = 'max-w-lg',
}: Readonly<Omit<Props, 'open'>>) {
  const ref = useRef<HTMLDialogElement>(null)
  const titleId = useId()

  // Before the element is removed, or the focus would not go back.
  useLayoutEffect(() => {
    const dialog = ref.current
    dialog?.showModal()
    return () => dialog?.close()
  }, [])

  // A click on the backdrop has the dialog itself as its target. It must start
  // there too: selecting text and letting go outside must not close the dialog.
  useLayoutEffect(() => {
    const dialog = ref.current
    let startedOutside = false
    const down = (e: MouseEvent) => {
      startedOutside = e.target === dialog
    }
    const click = (e: MouseEvent) => {
      if (startedOutside && e.target === dialog) onClose()
    }
    dialog?.addEventListener('mousedown', down)
    dialog?.addEventListener('click', click)
    return () => {
      dialog?.removeEventListener('mousedown', down)
      dialog?.removeEventListener('click', click)
    }
  }, [onClose])

  return (
    <dialog
      ref={ref}
      aria-labelledby={titleId}
      // Escape. The parent decides, by no longer rendering the dialog.
      onCancel={(e) => {
        e.preventDefault()
        onClose()
      }}
      // `!`, as a parent's `space-y-*` sets the margins of its children too.
      className={`!m-auto w-[calc(100%-2rem)] rounded-lg bg-white text-gray-900 shadow-xl backdrop:bg-black/40 ${maxWidth}`}
    >
      <div className="relative p-6">
        <h2 id={titleId} className="mb-4 pr-8 text-lg font-semibold text-gray-900">
          {title}
        </h2>
        {children}
        {/* Last, so that the content gets the focus first. */}
        <button
          type="button"
          onClick={onClose}
          className="absolute right-6 top-7 text-gray-400 hover:text-gray-600 transition-colors cursor-pointer"
          aria-label="Close"
        >
          <X className="h-5 w-5" />
        </button>
      </div>
    </dialog>
  )
}
