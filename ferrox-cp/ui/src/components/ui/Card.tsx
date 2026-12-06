import { ReactNode } from 'react'

export function Card({
  children,
  className = '',
}: Readonly<{
  children: ReactNode
  className?: string
}>) {
  return (
    <div className={`bg-white rounded-lg border border-gray-200 shadow-sm ${className}`}>
      {children}
    </div>
  )
}

export function CardHeader({ children }: Readonly<{ children: ReactNode }>) {
  return (
    <div className="px-6 py-4 border-b border-gray-200">{children}</div>
  )
}

export function CardBody({ children, className = '' }: Readonly<{ children: ReactNode; className?: string }>) {
  return <div className={`px-6 py-4 ${className}`}>{children}</div>
}
