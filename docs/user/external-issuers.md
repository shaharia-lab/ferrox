# Tokens from other platforms

Your partners and services may already sign their own JWTs. Ferrox can accept them, so nobody has to be given an API key. This guide helps you choose how, and shows how to add a partner.

## Which way to choose

| | Token exchange | Issuer policy |
|---|---|---|
| Use it for | Partners, when you run ferrox-cp | Your own services that sign their tokens, or when you don't run ferrox-cp |
| How it works | The partner exchanges its token at ferrox-cp for a Ferrox token, and calls the gateway with that | The caller sends its own token to the gateway |
| Set up in | The admin UI or API, while everything keeps running | The gateway's config file, read at startup |
| Limits | One rate limit and one token budget for the whole partner: those of its linked client | The same limits for each subject. No limit for all subjects together |
| Usage | In the control plane, as usage of the linked client | Only in logs, metrics and webhooks |

With `trust_claims: true` there is a third way: the issuer decides itself what its tokens may do. Use it only for issuers you control, such as ferrox-cp.

## Add a partner with token exchange

You need a running [control plane](../developer/deployment.md#control-plane-ferrox-cp) that the gateway [trusts](../developer/deployment.md#enable-jwt-auth-in-the-gateway). The commands use `$CP_ADMIN_KEY`, the admin key of the control plane.

### 1. Ask the partner for its details

- The `iss` value of its tokens.
- The URL where it publishes its public keys (JWKS).
- The signature algorithm, such as `RS256`.
- The `sub` values of the services that will call Ferrox.

Agree on an `aud` value that only tokens for your Ferrox have. Otherwise, a token that the partner made for another service would work here too.

### 2. Create a client for the partner

Its limits and budget apply to everything the partner does. Create one client per partner, so that partners don't share limits and you can tell their usage apart.

```bash
CLIENT_ID=$(curl -s -X POST http://localhost:9090/api/clients \
  -H "Authorization: Bearer $CP_ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "partner",
    "allowed_models": ["claude-sonnet"],
    "rpm": 60,
    "burst": 10,
    "token_ttl_seconds": 600
  }' | jq -r .id)
```

This client has a rate limit but no token budget. To set one, add `token_budget` and a `budget_period` of `daily` or `monthly`.

The response also has an API key. The partner doesn't need it, so don't pass it on.

### 3. Register the partner

```bash
PARTNER_ID=$(curl -s -X POST http://localhost:9090/api/federated-issuers \
  -H "Authorization: Bearer $CP_ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "Partner",
    "issuer": "https://partner.example.com",
    "jwks_uri": "https://partner.example.com/.well-known/jwks.json",
    "audience": "ferrox",
    "algorithms": ["RS256"],
    "allowed_subjects": ["team:ferrox:*"],
    "client_id": "'"$CLIENT_ID"'"
  }' | jq -r .id)
```

You can also do this in the admin UI, on the **Partners** page. The [API reference](api-reference.md#apifederated-issuers) describes each field.

### 4. Exchange a token and call the gateway

This is the partner's part. `$PARTNER_JWT` is a token that the partner signed.

```bash
FERROX_TOKEN=$(curl -s -X POST http://localhost:9090/token \
  -d grant_type=urn:ietf:params:oauth:grant-type:token-exchange \
  -d subject_token_type=urn:ietf:params:oauth:token-type:jwt \
  --data-urlencode "subject_token=$PARTNER_JWT" | jq -r .access_token)

curl http://localhost:8080/v1/chat/completions \
  -H "Authorization: Bearer $FERROX_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model": "claude-sonnet", "messages": [{"role": "user", "content": "Hello"}]}'
```

### 5. Disable the partner

```bash
curl -s -X PATCH "http://localhost:9090/api/federated-issuers/$PARTNER_ID" \
  -H "Authorization: Bearer $CP_ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"enabled": false}'
```

From now on, the exchange in step 4 fails with `invalid_request`. Ferrox tokens that the partner already has keep working until they expire. That takes at most the client's `token_ttl_seconds`, plus up to 60 seconds that the gateway tolerates for clocks that differ. So keep it short.

### If a partner's tokens are refused

Partners always get the same answer. The reason is in the log of the control plane, as `token exchange refused`. If it says that the client is not active, the client may have used up its token budget: the control plane then revokes it. It becomes active again by itself once it is [within its budget](virtual-keys.md#budget-periods).

## What partners need to know

You can pass this section on.

- **Reuse the Ferrox token.** Exchange your token once, and use the result until shortly before `expires_in` seconds have passed. Don't exchange for each request.
- A Ferrox token never lives longer than the token it was exchanged for.
- Your token needs the claims `iss`, `sub`, `aud` and `exp`.

| Answer | Meaning | What to do |
|---|---|---|
| `400` `invalid_request` from `/token` | A parameter is wrong, or your token was not accepted | Check the parameters, and the token's `iss`, `sub`, `aud`, `exp` and signature. If the same kind of token worked before, the budget may be used up. The answer doesn't give the reason: ask the operator |
| `400` `unsupported_grant_type` from `/token` | `grant_type` is wrong | Use the value from step 4 |
| `500` or `503` from `/token` | The control plane has a problem | Try again later |
| `401` from the gateway | The Ferrox token is not valid or has expired | Exchange again |
| `403` from the gateway | You may not use this model | Ask the operator |
| `429` from the gateway | The rate limit or token budget is used up | If there is a `Retry-After` header, wait that many seconds. Otherwise, try again later |

## Allowed subjects

A valid signature only proves that a token comes from the issuer. When many organisations share an issuer, such as a public identity provider or a CI service, everyone there can get such a token. `allowed_subjects` decides which of them you accept.

For example, a CI service signs all its tokens as `https://ci.example.com`, with subjects such as `org:partner:repo:app`:

| `allowed_subjects` | Accepts |
|---|---|
| `["org:partner:repo:app"]` | Only this repository |
| `["org:partner:*"]` | All repositories of the partner |
| `["org:partner*"]` | Also those of `org:partner-of-someone-else`. End a prefix with a separator |
| `["*"]` | Every customer of the CI service. Only for an issuer that belongs to the partner alone |

An [issuer policy](configuration.md#issuer-policies) has no such list. Don't use one for a shared issuer unless nobody else there can get a token with your `audience`.

## Limits of this version

- **An issuer policy has no total limit.** The issuer can create any number of subjects, and each has its own rate limit and budget. Use token exchange for one limit per partner.
- **A partner's token can be exchanged more than once** until it expires. All Ferrox tokens from it share the limits of the linked client.
- **Usage of issuers with a policy is not in the control plane's reports.**
- **A token can't be revoked.** Disabling a partner, or revoking its client, stops new tokens. Those already issued work until they expire.
