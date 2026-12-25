import { useState } from 'react'
import { useQuery, useMutation, useQueryClient } from '@tanstack/react-query'
import { Link } from 'react-router-dom'
import { Pencil, Plus, Trash2 } from 'lucide-react'
import { api, type Client, type FederatedIssuer } from '../api'
import { Card } from '../components/ui/Card'
import Badge from '../components/ui/Badge'
import Button from '../components/ui/Button'
import ClientStatus from '../components/ClientStatus'
import Dialog from '../components/ui/Dialog'
import PartnerForm from '../components/PartnerForm'
import PartnerStatus from '../components/PartnerStatus'

function LinkedClient({ client, id }: Readonly<{ client?: Client; id: string }>) {
  return (
    <span className="inline-flex items-center gap-2">
      <Link to={`/clients/${id}`} className="text-indigo-600 hover:text-indigo-800">
        {client?.name ?? id}
      </Link>
      {client && !client.active && <ClientStatus client={client} />}
    </span>
  )
}

function DeletePartner({
  partner,
  onClose,
}: Readonly<{ partner: FederatedIssuer; onClose: () => void }>) {
  const qc = useQueryClient()
  const remove = useMutation({
    mutationFn: () => api.federatedIssuers.delete(partner.id),
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['federated-issuers'] })
      onClose()
    },
  })

  return (
    <Dialog open onClose={onClose} title="Delete partner">
      <div className="space-y-4">
        <p className="text-sm text-gray-600">
          Are you sure you want to delete <strong>{partner.name}</strong>? It can
          no longer exchange tokens. Tokens that were already issued stay valid
          until they expire. The linked client is not changed.
        </p>
        {remove.isError && (
          <p role="alert" className="text-sm text-red-600">
            {remove.error.message}
          </p>
        )}
        <div className="flex justify-end gap-2">
          <Button variant="secondary" onClick={onClose}>
            Cancel
          </Button>
          <Button
            variant="danger"
            // Not a disabled button: that would lose the keyboard focus.
            onClick={() => !remove.isPending && remove.mutate()}
          >
            {remove.isPending ? 'Deleting…' : 'Delete'}
          </Button>
        </div>
      </div>
    </Dialog>
  )
}

export default function Partners() {
  const qc = useQueryClient()
  // The partner in the form; `'new'` for an empty form.
  const [editing, setEditing] = useState<FederatedIssuer | 'new' | null>(null)
  const [deleting, setDeleting] = useState<FederatedIssuer | null>(null)

  const partners = useQuery<FederatedIssuer[]>({
    queryKey: ['federated-issuers'],
    queryFn: () => api.federatedIssuers.list(1000),
  })
  const clients = useQuery<Client[]>({
    queryKey: ['clients'],
    queryFn: () => api.clients.list(1000),
  })

  const toggle = useMutation({
    mutationFn: (p: FederatedIssuer) =>
      api.federatedIssuers.update(p.id, { enabled: !p.enabled }),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['federated-issuers'] }),
  })

  return (
    <div className="space-y-6">
      <div className="flex items-center justify-between">
        <div>
          <h1 className="text-2xl font-bold text-gray-900">Partners</h1>
          <p className="text-sm text-gray-500 mt-1">
            Partners that sign their own JWTs, and the client whose limits apply
          </p>
        </div>
        <Button onClick={() => setEditing('new')} disabled={!clients.data}>
          <Plus className="h-4 w-4" />
          New partner
        </Button>
      </div>

      {toggle.isError && (
        <p role="alert" className="text-sm text-red-600">
          Could not change {toggle.variables.name}: {toggle.error.message}
        </p>
      )}
      {clients.isError && (
        <p role="alert" className="text-sm text-red-600">
          Failed to load clients, so partners can't be added or edited.
        </p>
      )}

      <Card>
        {partners.isLoading && (
          <div className="px-6 py-8 text-center text-sm text-gray-500">
            Loading…
          </div>
        )}
        {partners.isError && (
          <div className="px-6 py-8 text-center text-sm text-red-500">
            Failed to load partners.
          </div>
        )}
        {partners.data && (
          <div className="overflow-x-auto">
            <table className="w-full text-sm">
              <thead className="bg-gray-50 text-xs text-gray-500 uppercase tracking-wide">
                <tr>
                  <th className="px-6 py-3 text-left">Name</th>
                  <th className="px-6 py-3 text-left">Issuer</th>
                  <th className="px-6 py-3 text-left">Client</th>
                  <th className="px-6 py-3 text-left">Status</th>
                  <th className="px-6 py-3 text-right">Actions</th>
                </tr>
              </thead>
              <tbody className="divide-y divide-gray-100">
                {partners.data.length === 0 && (
                  <tr>
                    <td colSpan={5} className="px-6 py-8 text-center text-gray-500">
                      No partners yet.
                    </td>
                  </tr>
                )}
                {partners.data.map((p) => (
                  <tr key={p.id} className="hover:bg-gray-50">
                    <td className="px-6 py-3 font-medium text-gray-900">{p.name}</td>
                    <td className="px-6 py-3 text-gray-600 break-all">
                      {p.issuer}
                      {p.allowed_subjects.includes('*') && (
                        <span className="ml-2 whitespace-nowrap">
                          <Badge variant="yellow">all subjects allowed</Badge>
                        </span>
                      )}
                    </td>
                    <td className="px-6 py-3">
                      <LinkedClient
                        id={p.client_id}
                        client={clients.data?.find((c) => c.id === p.client_id)}
                      />
                    </td>
                    <td className="px-6 py-3">
                      <PartnerStatus partner={p} />
                    </td>
                    <td className="px-6 py-3 whitespace-nowrap">
                      <div className="flex justify-end">
                        <Button
                          variant="ghost"
                          size="sm"
                          onClick={() => !toggle.isPending && toggle.mutate(p)}
                          aria-label={`${p.enabled ? 'Disable' : 'Enable'} ${p.name}`}
                        >
                          {p.enabled ? 'Disable' : 'Enable'}
                        </Button>
                        <Button
                          variant="ghost"
                          size="sm"
                          disabled={!clients.data}
                          onClick={() => setEditing(p)}
                          aria-label={`Edit ${p.name}`}
                        >
                          <Pencil className="h-3.5 w-3.5" />
                          Edit
                        </Button>
                        <Button
                          variant="ghost"
                          size="sm"
                          onClick={() => setDeleting(p)}
                          className="text-red-600 hover:bg-red-50"
                          aria-label={`Delete ${p.name}`}
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                          Delete
                        </Button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </Card>

      {editing && clients.data && (
        <Dialog
          open
          onClose={() => setEditing(null)}
          title={editing === 'new' ? 'New partner' : 'Edit partner'}
        >
          <PartnerForm
            partner={editing === 'new' ? undefined : editing}
            clients={clients.data}
            onSaved={() => setEditing(null)}
          />
        </Dialog>
      )}
      {deleting && (
        <DeletePartner partner={deleting} onClose={() => setDeleting(null)} />
      )}
    </div>
  )
}
