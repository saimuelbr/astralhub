# Astral Hub — Full Guideline

This guide explains how to configure Astral Hub for everyday use: WARP connections, provider accounts, egress routes, account strategies, and model combos.

The account limits in this guide are **recommendations based on real-world use**. Staying within the recommended range keeps usage normal. Going above the maximum for a provider increases the risk of abuse detection, account restrictions, and penalties.

## Endpoints & Connecting an Agent

Astral Hub listens locally by default at **`http://127.0.0.1:4319`**. Your agent never talks to the providers directly — it talks to Astral Hub, and Astral Hub forwards each request to the right provider, account, and egress route. Whatever protocol a model uses upstream, your agent always receives plain **Chat Completions** JSON.

Authentication is simple:

- If you set a gateway key (Settings → Access), send it as `Authorization: Bearer <gateway-key>` on every request.
- If you set no gateway key, requests from `127.0.0.1` work with no header; non-loopback clients are rejected.
- `GET /health` and `GET /live` from loopback work without a key. `GET /metrics` returns Prometheus text.

There are three ways to point an agent at Astral Hub:

### 1. Global (all providers, one endpoint)

```text
Base URL:  http://127.0.0.1:4319/v1
Models:    GET  /v1/models                     (every provider's models, listed once)
Chat:      POST /v1/chat/completions
```

`GET /v1/models` aggregates all enabled providers. Each model id can be used bare (`muse-ember-1.1-free`, routed to whichever provider's catalog contains it) or namespaced (`opencode/muse-ember-1.1-free` always targets that provider).

### 2. Per-provider (one base URL per provider)

Each provider has its own local base URL. `GET /<provider>/v1` confirms the service, and the `/models` and `/chat/completions` paths work exactly like the global ones, but scoped to that provider only.

| Provider | Agent base URL | Models | Chat |
|---|---|---|---|
| OpenCode | `http://127.0.0.1:4319/opencode/v1` | `GET /opencode/v1/models` | `POST /opencode/v1/chat/completions` |
| TokenHarbor | `http://127.0.0.1:4319/tokenharbor/v1` | `GET /tokenharbor/v1/models` | `POST /tokenharbor/v1/chat/completions` |
| NVIDIA NIM | `http://127.0.0.1:4319/nvidia/v1` | `GET /nvidia/v1/models` | `POST /nvidia/v1/chat/completions` |
| SandBase | `http://127.0.0.1:4319/sandbase/v1` | `GET /sandbase/v1/models` | `POST /sandbase/v1/chat/completions` |
| TokenRouter | `http://127.0.0.1:4319/tokenrouter/v1` | `GET /tokenrouter/v1/models` | `POST /tokenrouter/v1/chat/completions` |
| Numes.ai | `http://127.0.0.1:4319/numes/v1` | `GET /numes/v1/models` | `POST /numes/v1/chat/completions` |
| CCode | `http://127.0.0.1:4319/ccode/v1` | `GET /ccode/v1/models` | `POST /ccode/v1/chat/completions` |

### 3. Combos (virtual provider)

Combos act like one more provider, named `combos`. Only combo names work here — a real provider model id is rejected with `404` so the two never get confused.

```text
Base URL:  http://127.0.0.1:4319/combos/v1
Models:    GET  /combos/v1   (also GET /combos/v1/models)
Chat:      POST /combos/v1/chat/completions
```

`GET /v1/combos` still works as a legacy alias for listing combos.

### Example: OpenCode agent → Astral Hub (OpenCode provider)

In `opencode.json`, add a custom OpenAI-compatible provider pointing at the local OpenCode base URL, and select one of the models returned by `GET /opencode/v1/models`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "provider": {
    "astral-opencode": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "Astral Hub (OpenCode)",
      "options": {
        "baseURL": "http://127.0.0.1:4319/opencode/v1",
        "apiKey": "YOUR_GATEWAY_KEY"
      },
      "models": {
        "muse-ember-1.1-free": { "name": "Muse Ember 1.1 Free" }
      }
    }
  },
  "model": "astral-opencode/muse-ember-1.1-free"
}
```

Omit `apiKey` only when no gateway key is configured and the agent runs on the same machine. The same pattern works for every other provider — swap the base URL segment (`tokenharbor`, `nvidia`, `combos`, …) and the model id. Quick check in a terminal:

```bash
curl http://127.0.0.1:4319/opencode/v1/models -H "Authorization: Bearer YOUR_GATEWAY_KEY"
curl http://127.0.0.1:4319/opencode/v1/chat/completions \
  -H "Authorization: Bearer YOUR_GATEWAY_KEY" -H "Content-Type: application/json" \
  -d '{"model":"muse-ember-1.1-free","messages":[{"role":"user","content":"hi"}],"stream":false}'
```

## Quick Reference

| Provider | Recommended accounts | Maximum accounts | Account strategy | Route strategy |
|---|---|---|---|---|
| OpenCode | 4 | 6 | Fallback | One different route per account |
| TokenHarbor | 5 | 7 | Round-robin | 3 direct + 4 on WARP 1–4 |
| NVIDIA NIM | 2 | 3 | Round-robin | Direct, WARP 1, WARP 2 |
| SandBase | 2 | 4 | Fallback | Direct, WARP 1, WARP 2, WARP 3 |
| TokenRouter | 2 | 3 | Round-robin | Direct, WARP 1, WARP 2 |
| Numes.ai | 1 | 2 | Fallback | Direct, WARP 1 |
| CCode | 2 | 4 | Fallback | Direct, WARP 1, WARP 2, WARP 3 |

## WARP Connections

- **Recommended maximum: 5 simultaneous WARP connections.**
- Each connection provides a separate egress route with a different IP address, for native use inside Astral Hub.
- All connections are isolated in a sandbox. They do not affect your host system.
- You do **not** need a Cloudflare One / Cloudflare WARP client installed on your system.

Use different WARP routes for different accounts whenever the provider section below recommends it. Spreading accounts across routes is part of keeping usage looking normal.

## Providers

### OpenCode

- **Recommended:** 4 accounts
- **Maximum:** 6 accounts
- **Limits:** Free daily quota is individual per account. After the daily limit is reached, it resets **24 hours later**.
- **URL:** https://opencode.ai/console/

Create the OpenCode accounts **before** adding them to Astral Hub.

**Creating accounts**

- Recommended method: **Sign in with Google**.

**Recommended strategies**

- **Account strategy:** Fallback
- **Egress route strategy:** Give each account a different route. For example:
  - Account 1 — Direct (your real IP)
  - Account 2 — WARP 1
  - Account 3 — WARP 2
  - Account 4 — WARP 3
  - Account 5 — WARP 4
  - Account 6 — WARP 5

> **Warning:** If you have 6 OpenCode accounts in Astral Hub, use a different egress route for each account. When every available account has reached its daily limit, do **not** add more accounts to try to extend usage. That behavior can be detected as abuse and result in a direct flag on your digital fingerprint, blocking access to the provider for several days. Respect the maximum account limits.

### TokenHarbor

- **Recommended:** 5 accounts
- **Maximum:** 7 accounts
- **Limits:** Weekly quota, resetting every 7 days. It is a large quota — with the recommended number of accounts, used together with models from other providers in Astral Hub combos, you will rarely reach the weekly limit.
- **URL:** https://tokenharbor.ai

**Creating accounts**

- Only functional method at the moment: **Sign in with Google**.

**Recommended strategies**

- **Account strategy:** Round-robin
- **Egress route strategy:** With the recommended maximum of accounts, split them into two groups:
  - **Group 1 (3 accounts):** Direct route
  - **Group 2 (4 accounts):** WARP 1, WARP 2, WARP 3, WARP 4

> **Warning:** Do not exceed these limits. Above this number of accounts, the provider may start disabling accounts you have already added, and you may receive a flag and enter a blacklist.

### NVIDIA NIM

- **Recommended:** 2 accounts
- **Maximum:** 3 accounts
- **Limits:** 40 requests per minute per API key.
- **URL:** https://build.nvidia.com/

**Creating accounts**

- Recommended method: **Email and password, with phone number confirmation**. This is currently the only way to create an account.

**Recommended strategies**

- **Account strategy:** Round-robin
- **Egress route strategy:**
  - Account 1 — Direct
  - Account 2 — WARP 1
  - Account 3 — WARP 2

> **Note:** Used this way, problems are unlikely — this pattern does not trigger abuse systems, and up to the 3-account maximum is fine. Above that number, you may start facing account blocks.

### SandBase

- **Recommended:** 2 accounts
- **Maximum:** 4 accounts
- **Limits:** A generous free daily quota.
- **URL:** https://www.sandbase.ai

**Creating accounts**

- Recommended method: **Sign in with Google**.

**Recommended strategies**

- **Account strategy:** Fallback
- **Egress route strategy:**
  - Account 1 — Direct
  - Account 2 — WARP 1
  - Account 3 — WARP 2
  - Account 4 — WARP 3

> **Warning:** Do not exceed the maximum recommended number of accounts. It is not necessary, and it can lead to account blocks.

### TokenRouter

- **Recommended:** 2 accounts
- **Maximum:** 3 accounts
- **Limits:** A very generous daily quota.
- **URL:** https://www.tokenrouter.com

**Creating accounts**

- Recommended method: **Sign in with Google**.

**Recommended strategies**

- **Account strategy:** Round-robin
- **Egress route strategy:**
  - Account 1 — Direct
  - Account 2 — WARP 1
  - Account 3 — WARP 2

> **Warning:** Do not exceed the recommended limit, to avoid account bans for abusive activity.

### Numes.ai

- **Recommended:** 1 account
- **Maximum:** 2 accounts
- **Limits:** Uncertain. This is an extremely unstable provider.
- **URL:** https://numes.ai

**Creating accounts**

- Method: **Sign in with Google**.

**Recommended strategies**

- **Account strategy:** Fallback
- **Egress route strategy:**
  - Account 1 — Direct
  - Account 2 — WARP 1

> **Warning:** Do not exceed the maximum recommended number of accounts, as this can lead to account bans.

### CCode

- **Recommended:** 2 accounts
- **Maximum:** 4 accounts
- **Limits:** 10 USD per month. Per account: 2 USD every 5 hours, 5 USD per week, 10 USD per month.
- **URL:** https://ccode.si

**Creating accounts**

- Only functional method: **Sign in with GitHub**. Without GitHub login, you will not receive the monthly balance.

**Recommended strategies**

- **Account strategy:** Fallback
- **Egress route strategy:**
  - Account 1 — Direct
  - Account 2 — WARP 1
  - Account 3 — WARP 2
  - Account 4 — WARP 3

> **Warning:** Do not exceed the maximum number of accounts established in this guide. In testing, exceeding it caused a permanent blacklist flag on both the digital fingerprint and the IP range.

## Model Combos — My Own Recommendation

Use the **Combos** feature in Astral Hub.

A combo lets several models be used together behind a single model name. Astral Hub balances requests across the providers and models in the combo, which extends agentic usage further than any single provider account on its own.

- **Recommended combo strategy:** Round-robin

Combine providers with generous or complementary quotas — for example, TokenHarbor's weekly quota alongside another provider's daily quota — so no single account carries all the traffic.

## Golden Rules

1. **Respect the maximum account count for every provider.** Exceeding it is the main cause of flags, restrictions, and bans.
2. **Spread accounts across different egress routes** as described per provider. Do not run every account from the same IP unless the guide says to.
3. **When every account of a provider hits its limit, stop.** Do not add more accounts to chase more quota.
4. **Stay at or below 5 simultaneous WARP connections.**
5. **Create the provider accounts first**, then add them to Astral Hub with the recommended account strategy and route assignment.
6. **Prefer combos** to spread load across providers instead of adding more accounts to a single provider.

The limits above are there for a reason. Astral Hub is designed to make normal, distributed use work well — not to push providers past what they allow.
