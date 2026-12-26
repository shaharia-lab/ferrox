import { useState } from 'react'
import { useMutation, useQueryClient } from '@tanstack/react-query'
import {
  api,
  type Client,
  type CreateFederatedIssuerRequest,
  type FederatedIssuer,
} from '../api'
import Button from './ui/Button'
import Input from './ui/Input'
import Label from './ui/Label'
import Select from './ui/Select'

const ALGORITHMS = [
  'RS256', 'RS384', 'RS512',
  'PS256', 'PS384', 'PS512',
  'ES256', 'ES384', 'EdDSA',
]

const EMPTY: CreateFederatedIssuerRequest = {
  name: '',
  issuer: '',
  jwks_uri: '',
  audience: '',
  algorithms: ['RS256'],
  allowed_subjects: [],
  client_id: '',
  enabled: true,
}

/** Only what was changed, so that saving doesn't undo a change made elsewhere. */
function changedFields(
  form: CreateFederatedIssuerRequest,
  partner: FederatedIssuer,
): Partial<CreateFederatedIssuerRequest> {
  const keys = Object.keys(form) as (keyof CreateFederatedIssuerRequest)[]
  return Object.fromEntries(
    keys
      .filter((key) => JSON.stringify(form[key]) !== JSON.stringify(partner[key]))
      .map((key) => [key, form[key]]),
  )
}

function initialForm(partner?: FederatedIssuer): CreateFederatedIssuerRequest {
  if (!partner) return EMPTY
  const { name, issuer, jwks_uri, audience, algorithms, allowed_subjects, client_id, enabled } =
    partner
  return { name, issuer, jwks_uri, audience, algorithms, allowed_subjects, client_id, enabled }
}

/** Adds a partner, or edits the given one. */
export default function PartnerForm({
  partner,
  clients,
  onSaved,
}: Readonly<{
  partner?: FederatedIssuer
  clients: Client[]
  onSaved: () => void
}>) {
  const qc = useQueryClient()
  const [form, setForm] = useState(() => initialForm(partner))
  const [subjects, setSubjects] = useState(form.allowed_subjects.join('\n'))

  const allowedSubjects = subjects
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean)

  const save = useMutation({
    mutationFn: () => {
      const body = { ...form, allowed_subjects: allowedSubjects }
      return partner
        ? api.federatedIssuers.update(partner.id, changedFields(body, partner))
        : api.federatedIssuers.create(body)
    },
    onSuccess: () => {
      qc.invalidateQueries({ queryKey: ['federated-issuers'] })
      onSaved()
    },
  })

  function set(change: Partial<CreateFederatedIssuerRequest>) {
    setForm((f) => ({ ...f, ...change }))
  }

  function toggleAlgorithm(algorithm: string, checked: boolean) {
    set({
      algorithms: checked
        ? [...form.algorithms, algorithm]
        : form.algorithms.filter((a) => a !== algorithm),
    })
  }

  return (
    <form
      onSubmit={(e) => {
        e.preventDefault()
        // Not a disabled button: that would lose the keyboard focus.
        if (!save.isPending) save.mutate()
      }}
      className="space-y-4"
    >
      <div className="space-y-1.5">
        <Label htmlFor="p-name">Name *</Label>
        <Input
          id="p-name"
          value={form.name}
          onChange={(e) => set({ name: e.target.value })}
          required
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="p-issuer">Issuer (iss) *</Label>
        <Input
          id="p-issuer"
          value={form.issuer}
          onChange={(e) => set({ issuer: e.target.value })}
          placeholder="https://partner.example.com"
          required
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="p-jwks">JWKS URL *</Label>
        <Input
          id="p-jwks"
          type="url"
          value={form.jwks_uri}
          onChange={(e) => set({ jwks_uri: e.target.value })}
          placeholder="https://partner.example.com/.well-known/jwks.json"
          required
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="p-audience">Audience (aud) *</Label>
        <Input
          id="p-audience"
          value={form.audience}
          onChange={(e) => set({ audience: e.target.value })}
          required
        />
      </div>
      <fieldset>
        <legend className="text-sm font-medium text-gray-700">
          Signature algorithms *
        </legend>
        <div className="mt-1.5 grid grid-cols-3 gap-2">
          {ALGORITHMS.map((algorithm) => (
            <label key={algorithm} className="flex items-center gap-2 text-sm text-gray-700">
              <input
                type="checkbox"
                checked={form.algorithms.includes(algorithm)}
                onChange={(e) => toggleAlgorithm(algorithm, e.target.checked)}
              />
              {algorithm}
            </label>
          ))}
        </div>
      </fieldset>
      <div className="space-y-1.5">
        <Label htmlFor="p-subjects">Allowed subjects (sub), one per line *</Label>
        <textarea
          id="p-subjects"
          rows={3}
          value={subjects}
          onChange={(e) => setSubjects(e.target.value)}
          aria-describedby="p-subjects-help"
          className="block w-full rounded-md border border-gray-300 px-3 py-2 text-sm shadow-sm focus:border-indigo-500 focus:outline-none focus:ring-1 focus:ring-indigo-500"
          required
        />
        <p id="p-subjects-help" className="text-xs text-gray-500">
          An exact value, or a prefix that ends in *, such as team:ferrox:*
        </p>
        <output className="block">
          {allowedSubjects.includes('*') && (
            <p className="rounded-md bg-yellow-50 border border-yellow-200 px-4 py-3 text-sm text-yellow-800">
              <strong>*</strong> allows everyone who can get a token from this
              issuer. Use it only if the issuer belongs to the partner alone.
            </p>
          )}
        </output>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="p-client">Client *</Label>
        <Select
          id="p-client"
          value={form.client_id}
          onChange={(e) => set({ client_id: e.target.value })}
          aria-describedby="p-client-help"
          required
        >
          <option value="">Select a client</option>
          {clients.map((c) => (
            <option key={c.id} value={c.id}>
              {c.active ? c.name : `${c.name} (not active)`}
            </option>
          ))}
        </Select>
        <p id="p-client-help" className="text-xs text-gray-500">
          The limits and budget of this client apply to the partner.
        </p>
      </div>
      <label className="flex items-center gap-2 text-sm font-medium text-gray-700">
        <input
          type="checkbox"
          checked={form.enabled}
          onChange={(e) => set({ enabled: e.target.checked })}
        />
        Enabled
      </label>
      {save.isError && (
        <p role="alert" className="text-sm text-red-600">
          {save.error.message}
        </p>
      )}
      <div className="flex justify-end pt-2">
        <Button type="submit">
          {save.isPending ? 'Saving…' : 'Save partner'}
        </Button>
      </div>
    </form>
  )
}
