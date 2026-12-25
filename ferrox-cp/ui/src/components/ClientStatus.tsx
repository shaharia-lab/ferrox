import type { Client } from '../api'
import Badge from './ui/Badge'

/** Whether a client can get tokens, and if not, whether that will change by itself. */
export default function ClientStatus({ client }: Readonly<{ client: Client }>) {
  if (client.active) return <Badge variant="green">active</Badge>
  if (client.revoked_for_budget) return <Badge variant="yellow">over budget</Badge>
  return <Badge variant="red">revoked</Badge>
}
