const STORAGE_KEY = 'ferrox_admin_key'

// The key is kept only until the tab is closed. Earlier versions kept it in
// localStorage, without an end: remove what they left there.
localStorage.removeItem(STORAGE_KEY)

export function getAdminKey(): string | null {
  return sessionStorage.getItem(STORAGE_KEY)
}

export function setAdminKey(key: string): void {
  sessionStorage.setItem(STORAGE_KEY, key)
}

export function clearAdminKey(): void {
  sessionStorage.removeItem(STORAGE_KEY)
}

function authHeaders(): Record<string, string> {
  const key = getAdminKey()
  return key ? { Authorization: `Bearer ${key}` } : {}
}

async function request<T>(path: string, init: RequestInit = {}): Promise<T> {
  const res = await fetch(path, {
    ...init,
    headers: {
      'Content-Type': 'application/json',
      ...authHeaders(),
      ...(init.headers as Record<string, string> | undefined),
    },
  })
  if (!res.ok) {
    const body = await res.text()
    throw new ApiError(res.status, errorMessage(body))
  }
  if (res.status === 204) return undefined as T
  return res.json() as Promise<T>
}

/** The `message` of an API error, or the whole body if it has none. */
function errorMessage(body: string): string {
  try {
    const { message } = JSON.parse(body) as { message?: unknown }
    return typeof message === 'string' ? message : body
  } catch {
    return body
  }
}

export class ApiError extends Error {
  constructor(public status: number, message: string) {
    super(message)
  }
}

// ── Types ─────────────────────────────────────────────────────────────────────

export interface Client {
  id: string
  name: string
  description?: string
  allowed_models: string[]
  rpm: number
  burst: number
  token_ttl_seconds: number
  active: boolean
  created_at: string
  revoked_at?: string
  revoked_for_budget: boolean
  token_budget?: number
  budget_period?: string
  budget_reset_at?: string
}

export interface CreateClientRequest {
  name: string
  description?: string
  allowed_models: string[]
  rpm: number
  burst: number
  token_ttl_seconds: number
  token_budget?: number
  budget_period?: string
}

export interface UpdateBudgetRequest {
  token_budget?: number
  budget_period?: string
}

export interface CreateClientResponse extends Client {
  api_key: string
}

export interface UsageDetailRecord {
  request_id: string
  model: string
  provider: string
  prompt_tokens: number
  completion_tokens: number
  total_tokens: number
  latency_ms?: number
  created_at: string
}

export interface UsageSummary {
  total_prompt_tokens: number
  total_completion_tokens: number
  total_tokens: number
  request_count: number
}

export interface UsageStats {
  last_24h: UsageSummary
  last_7d: UsageSummary
  last_30d: UsageSummary
}

export interface SigningKey {
  kid: string
  algorithm: string
  active: boolean
  created_at: string
  retired_at?: string
}

export interface AuditEntry {
  id: number
  client_id?: string
  event: string
  metadata?: Record<string, unknown>
  created_at: string
}

export interface CreateFederatedIssuerRequest {
  name: string
  issuer: string
  jwks_uri: string
  audience: string
  algorithms: string[]
  allowed_subjects: string[]
  client_id: string
  enabled: boolean
}

export interface FederatedIssuer extends CreateFederatedIssuerRequest {
  id: string
  created_at: string
  updated_at: string
}

// ── API calls ─────────────────────────────────────────────────────────────────

export const api = {
  clients: {
    list: (limit = 100, offset = 0) =>
      request<Client[]>(`/api/clients?limit=${limit}&offset=${offset}`),
    get: (id: string) => request<Client>(`/api/clients/${id}`),
    create: (body: CreateClientRequest) =>
      request<CreateClientResponse>('/api/clients', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    revoke: (id: string) =>
      request<void>(`/api/clients/${id}`, { method: 'DELETE' }),
    usage: (id: string) =>
      request<UsageStats>(`/api/clients/${id}/usage`),
    usageDetails: (id: string, params?: { from?: string; to?: string; model?: string; limit?: number; offset?: number }) => {
      const q = new URLSearchParams()
      if (params?.from) q.set('from', params.from)
      if (params?.to) q.set('to', params.to)
      if (params?.model) q.set('model', params.model)
      if (params?.limit != null) q.set('limit', String(params.limit))
      if (params?.offset != null) q.set('offset', String(params.offset))
      return request<UsageDetailRecord[]>(`/api/clients/${id}/usage/details?${q}`)
    },
    updateBudget: (id: string, body: UpdateBudgetRequest) =>
      request<Client>(`/api/clients/${id}/budget`, {
        method: 'PATCH',
        body: JSON.stringify(body),
      }),
    reactivate: (id: string) =>
      request<void>(`/api/clients/${id}/reactivate`, { method: 'POST' }),
  },
  federatedIssuers: {
    list: (limit = 100, offset = 0) =>
      request<FederatedIssuer[]>(`/api/federated-issuers?limit=${limit}&offset=${offset}`),
    create: (body: CreateFederatedIssuerRequest) =>
      request<FederatedIssuer>('/api/federated-issuers', {
        method: 'POST',
        body: JSON.stringify(body),
      }),
    update: (id: string, body: Partial<CreateFederatedIssuerRequest>) =>
      request<FederatedIssuer>(`/api/federated-issuers/${id}`, {
        method: 'PATCH',
        body: JSON.stringify(body),
      }),
    delete: (id: string) =>
      request<void>(`/api/federated-issuers/${id}`, { method: 'DELETE' }),
  },
  signingKeys: {
    list: () => request<SigningKey[]>('/api/signing-keys'),
    rotate: () =>
      request<SigningKey>('/api/signing-keys/rotate', { method: 'POST' }),
  },
  audit: {
    list: (params: {
      client_id?: string
      event?: string
      since?: string
      limit?: number
      offset?: number
    }) => {
      const q = new URLSearchParams()
      if (params.client_id) q.set('client_id', params.client_id)
      if (params.event) q.set('event', params.event)
      if (params.since) q.set('since', params.since)
      if (params.limit != null) q.set('limit', String(params.limit))
      if (params.offset != null) q.set('offset', String(params.offset))
      return request<AuditEntry[]>(`/api/audit?${q}`)
    },
  },
}
