import type { FederatedIssuer } from '../api'
import Badge from './ui/Badge'

export default function PartnerStatus({
  partner,
}: Readonly<{ partner: FederatedIssuer }>) {
  return partner.enabled ? (
    <Badge variant="green">enabled</Badge>
  ) : (
    <Badge>disabled</Badge>
  )
}
