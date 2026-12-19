# Antigravity local API gateway (`agy-gateway`)

Rust API gateway exposing Antigravity (`agy`) models (`gemini-4-*`, `claude-opus-5-5-*`,
`claude-sonnet-5-5-*`, …) over standard APIs. Upstream requests use the same wire format as the
official antigravity-cli (header order, protojson body encoding, gzip framing).

> Unofficial and not affiliated with Google. It uses your own Antigravity login; check the
> Antigravity terms before using it and use it at your own risk.

| Endpoint | Protocol |
|---|---|
| `POST /v1/messages`, `/v1/messages/count_tokens` | Anthropic Messages (Claude Code) |
| `POST /v1/chat/completions` | OpenAI Chat Completions |
| `POST /v1/responses` | OpenAI Responses (Codex `wire_api="responses"`) |
| `GET /v1/models`, `/health` | — |

Supports tool calling (incl. parallel calls and Codex custom tools), images (`inlineData`, all three
protocols), streaming (SSE) and thinking (Anthropic `thinking` blocks / Chat `reasoning_content` /
Responses `reasoning` items). Listens on `127.0.0.1:8793` by default. It does no auth of its own,
so keep it on localhost.

## Build & run

```sh
cargo build --release
./target/release/agy-gateway                 # 127.0.0.1:8793
./target/release/agy-gateway --help
cargo test --release                         # unit + wire parity + OAuth refresh tests
GW=http://127.0.0.1:8793 IMG=some.jpg python3 scripts/live_check.py   # live smoke test
```

Claude Code: `ANTHROPIC_BASE_URL=http://127.0.0.1:8793 ANTHROPIC_AUTH_TOKEN=dummy claude --model gemini-4-hydrogen`.
Codex/Hermes: base URL `http://127.0.0.1:8793/v1`.

## One model per family, level from the effort setting

`/v1/models` lists one entry per family (`gemini-4-neon`, `gemini-4-carbon`, `gemini-4-hydrogen`,
`claude-opus-5-5`, `claude-sonnet-5-5`) plus the orchestrators. The thinking level comes from the
request's effort, so a client's own effort/reasoning picker selects it:

| Request effort | Level |
|---|---|
| `none`, `minimal`, `low` | `low` |
| `medium` (or no effort) | `medium` |
| `high` | `high` |
| `xhigh`, `max`, `ultra` | the family's top level (`xhigh` for neon/hydrogen, `high` otherwise) |

The effort is read from `reasoning_effort` (Chat Completions), `reasoning.effort` (Responses) or
`output_config.effort` (Anthropic). Each entry in `/v1/models` carries its `reasoning_efforts`.
Levelled names such as `gemini-4-neon-high` still work and keep their level whatever the effort
says. The log line shows the mapping: `model=gemini-4-neon effort=high->gemini-4-neon-high`.

Hermes example (`config.yaml`):

```yaml
providers:
  agy-gateway:
    base_url: http://127.0.0.1:8793/v1
    api_mode: chat_completions
    models:
      gemini-4-neon:
        reasoning_efforts: [low, medium, high, xhigh]
      gemini-4-carbon:
        reasoning_efforts: [low, medium, high]
```

## Live model catalog

The model list is agy's own: at startup, and again in the background when a request or a
`/v1/models` call finds the held copy older than 15 minutes, the gateway sends the call agy
makes each time it starts, `POST /v1internal:fetchAvailableModels` with the body
`{"project":"aicode-consumers"}` (uncompressed, so the `streamGenerateContent` header list
without `Content-Encoding`). Listed models and their order come from `agentModelSorts`, effort
families from `groupedModels`, `model_enum` from each entry's `model`. A new model is callable
and listed without a rebuild; the log line names added and removed slugs. A failed fetch keeps
the copy in use (the built-in copy before the first success) and retries after 30 s, doubling
up to 10 minutes. `/health` reports `model_catalog` (`live`, `models`, `age_s`, `last_error`).

## Linux aarch64

Pure Rust (rustls+ring, no OpenSSL). It builds as a static musl binary:

```sh
./scripts/build-linux-aarch64.sh   # on macOS: rust-lld + Xcode clang (see .cargo/config.toml)
# -> target/aarch64-unknown-linux-musl/release/agy-gateway  (ELF aarch64, statically linked)
```

On a Linux aarch64 host you can also run `cargo build --release` there directly (TLS roots are
built in via webpki-roots, so it needs no system CA files).

## Tokens

* **macOS**: by default the keychain item agy maintains (service `gemini`).
* **Linux / `--token-file`**: `~/.config/agy-gateway/token.json`, either flat
  `{"access_token","refresh_token","expiry"|"expires_at"}` or agy's `{"token":{…}}` shape.
  Create it on a Mac with `agy-gateway export-token`, which writes the file with mode 0600, then copy it over.
* **Refresh**: when the token has expired (or upstream returns 401), the gateway refreshes it with
  the `refresh_token` against `oauth2.googleapis.com/token`. Client credentials come from
  `--oauth-client file.json`, from `AGY_OAUTH_CLIENT_ID` / `AGY_OAUTH_CLIENT_SECRET`,
  from `client_id`/`client_secret` keys in the token file, or from `~/.config/agy-gateway/oauth_client.json`.
  File tokens are written back atomically (0600). A keychain token is refreshed only in memory,
  because the keychain item belongs to agy.
* `agy-gateway check-token` shows the token status.
* **Re-login required**: if the refresh_token is rejected (`invalid_grant` etc.), missing, or upstream
  still returns 401 after a refresh, errors tell you to run `agy login`, then
  `agy-gateway export-token`, and copy the token file to the gateway host.
  `/health` reports `reauth_required` (bool) and `token_error` (short text of the last token/refresh
  error, or `null`); both reset after the next successful token load/refresh. Transient refresh
  failures (network, HTTP 5xx/429) set `token_error` but not `reauth_required`.

## Upstream wire format (captured antigravity-cli traffic)

* Request line and headers are written raw, in agy's exact order and casing: `Host, User-Agent,
  Content-Length, Authorization, Content-Encoding: gzip, Content-Type, Accept-Encoding: gzip`.
  Nothing else is added.
* JSON body uses protojson rules (`src/wire.rs`): proto field order, `", "` / `":"` separators,
  sorted maps/Structs, Go float formatting and zero-value omission. Requests captured from the official CLI
  are kept private: parity tests run against a local fixture (`tests/fixtures/agy_flows.json.gz`)
  when present and are skipped otherwise (`tests/parity.rs`). With the fixture, each captured body
  is re-encoded byte for byte, including the full envelope rebuild.
* `labels` / `sessionId` / `requestId`: `model_enum` comes from agy's own `fetchAvailableModels`
  catalog and covers every listed slug. `last_step_index`, `request_id -N` and the `requestId` step
  follow agy's step numbering, which was verified on all multi-turn captured flows.
  Conversation identity works like agy's cascade: a new conversation gets random
  cascade/trajectory/session ids, and later turns are linked to them through a history-prefix
  fingerprint store. If the store has no entry (for example after a restart), the gateway derives
  ids deterministically from the seed and the first message.
* gzip: header (`1f8b08000000000000ff`) and the deflate stream match Go's `compress/flate` output
  byte for byte (`src/goflate.rs`); `gzip_len` is asserted for every sample flow.
* System prompt placement: the client's system prompt is sent as a leading
  `<operator_instructions>` user turn, and `systemInstruction` carries a short fixed prefix
  (`--system-prefix`). Use `--no-strip-harness-identity` to send the system prompt verbatim in
  `systemInstruction` instead.
* Companion calls: the startup lifecycle (`loadCodeAssist`, `fetchUserInfo`, `fetchAdminControls`,
  `retrieveUserQuotaSummary`, `listExperiments`, `fetchConfig`/`fetchLicenses`, `fetchAvailableModels`,
  `writeTrajectoryAcls`) and the usage log request are sent like the CLI's (`src/lifecycle.rs`).
  `X-Aicode-Account-Track` is derived from the `loadCodeAssist` response and only sent when the
  account uses it.

## Known notes

* `thoughtSignature` and the conversation store live only in memory. Server-side tools
  (web_search and similar) are not forwarded. `count_tokens` is an estimate (~4 chars/token).
* The standalone binary uses rustls. When embedded in kapi the gateway uses kapi's egress TLS
  client profile (Go `crypto/tls` shape) through `net::set_default_connector`.
* The local fixture was captured with antigravity-cli 1.5.32; the header/UA constants follow 1.6.0.
