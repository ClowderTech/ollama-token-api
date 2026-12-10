# Ollama Token API

The **ollama-token-api** project adds bearer authentication to Ollama, allowing
users to secure their access without needing different client libraries. It
validates tokens stored in a PostgreSQL database and reverse proxies requests to an
Ollama (or llama.cpp) server.

On top of plain proxying, it includes a **compatibility layer** that rewrites
OpenAI Responses API requests (as sent by clients like Codex CLI) so they work
against Ollama/llama.cpp backends that don't fully implement that API —
flattening namespaced tools, stubbing `web_search`, normalizing reasoning
items, and restoring names and usage fields on the way back.

The server is written in Rust using [warp](https://docs.rs/warp),
[SeaORM](https://www.sea-ql.org/SeaORM/), and [tokio](https://tokio.rs), and
listens on `0.0.0.0:8000`.

## Table of Contents

- [Features](#features)
- [How It Works](#how-it-works)
- [Configuration](#configuration)
- [Installation](#installation)
  - [Using Docker (Recommended)](#using-docker-recommended)
  - [Manual Installation](#manual-installation)
- [Usage](#usage)
  - [Managing Tokens](#managing-tokens)
- [Contributing](#contributing)
- [License](#license)

## Features

- **Bearer Authorization:** Validate OAuth2 bearer tokens stored in PostgreSQL
  before proxying any request.
- **PostgreSQL Token Storage:** Tokens are looked up in the `tokens` table via
  SeaORM.
- **Reverse Proxying:** Stream requests and responses (including SSE) through to
  the configured Ollama server.
- **Responses API Compatibility:** Rewrite OpenAI Responses API requests so they
  work with Ollama/llama.cpp, and restore the original shape on the response.
- **Streaming-Safe:** Handle `text/event-stream` responses line by line without
  buffering the whole stream, and patch multibyte UTF-8 safely across chunk
  boundaries.
- **Configurable:** Everything is configured through environment variables.

## How It Works

1. **Authentication.** Every request must include an `Authorization: Bearer
   <token>` header. The token is checked against the `token` column in the
   PostgreSQL `tokens` table. Unauthenticated requests receive a `401`.
2. **Request rewrite.** For requests matching the Responses API path (by
   default `/v1/responses`), the JSON body is normalized before forwarding:
   - `namespace`-wrapped tools are flattened into plain `function` tools with a
     `namespace__name` wire name, and an alias is recorded.
   - `web_search` tools are replaced with a stub function (or dropped, based on
     configuration).
   - Nested/double-nested `function` wrappers are unwrapped.
   - `function_call` items and `tool_choice` are rewritten to use the flattened
     wire names.
   - Reasoning input items with a missing or `null` `summary` are normalized to
     `[]` (llama.cpp rejects `summary: null`), and empty reasoning items are
     dropped.
   - `system`/`developer` messages are hoisted to the front of the input.
3. **Proxying.** The (possibly rewritten) request is forwarded to `OLLAMA_URL`.
   An optional `UPSTREAM_API_KEY` is attached as a bearer token for the
   upstream. Hop-by-hop headers are stripped and request bodies are capped at
   32 MB.
4. **Response restore.** For JSON and SSE responses, flattened tool names are
   mapped back to their original `name`/`namespace`, and `usage` objects are
   patched to include `output_tokens_details.reasoning_tokens` so clients that
   expect that field don't break.

## Configuration

All configuration is done through environment variables.

| Variable | Required | Default | Description |
| --- | --- | --- | --- |
| `DATABASE_URL` | Yes | — | PostgreSQL connection string, e.g. `postgres://user:pass@host:5432/ollama`. Tokens are read from the `tokens` table. |
| `OLLAMA_URL` | Yes | — | Base URL of the Ollama/llama.cpp server to proxy to. A trailing slash is ignored. |
| `UPSTREAM_API_KEY` | No | _(empty)_ | If set, sent to the upstream as `Authorization: Bearer <key>`. |
| `TESTING` | No | `false` | When enabled (any value other than empty, `0`, or `false`), the literal token `testing` bypasses the database check. |
| `RESPONSES_PATH_RE` | No | `/v1/responses/?$` | Regular expression matching request paths that receive the compatibility rewrite. |
| `CODEX_WEB_SEARCH` | No | `stub` | How to handle `web_search` tools: `stub` replaces them with a stub function, `drop` removes them. |
| `TOOL_STRICT` | No | `fill` | When not `leave`, missing `strict` flags on function tools are filled with `true`. |
| `TOOL_COMPAT_LOG` | No | `1` | When not `0`, log what the compatibility layer flattened, stubbed, dropped, and restored. |

## Installation

### Using Docker (Recommended)

You can deploy this API using Docker. The official Docker image is available on
both GitHub and our private registry.

#### Pulling Docker Image from Public Registry

```sh
docker pull ghcr.io/clowdertech/ollama-token-api:latest
```

Or, for a specific tag:

```sh
docker pull ghcr.io/clowdertech/ollama-token-api:<tag>
```

#### Pulling Docker Image from Private Forgejo Registry

If you aim to contribute or access the latest development builds, use our
dedicated registry.

```sh
docker pull git.clowdertech.com/clowdertech/ollama-token-api:master
```

#### Running with Docker Compose

A `docker-compose.yaml` is provided. It reads environment variables from a
`.env` file in the project root:

```sh
docker compose up --build
```

Create a `.env` file with at least the required variables:

```dotenv
DATABASE_URL=postgres://user:pass@localhost:5432/ollama
OLLAMA_URL=http://host.docker.internal:11434
```

### Manual Installation

Build from source with a stable Rust toolchain (the project uses the 2024
edition):

```sh
cargo build --release
```

The binary is written to `target/release/ollama-token-api`. Provide the
required environment variables (`DATABASE_URL` and `OLLAMA_URL`) and run it:

```sh
DATABASE_URL=postgres://localhost:5432/ollama \
OLLAMA_URL=http://localhost:11434 \
./target/release/ollama-token-api
```

The server listens on `0.0.0.0:8000`.

## Usage

Once installed, point your Ollama client at the proxy instead of Ollama
directly, and send requests with an authenticated bearer token:

```sh
curl http://localhost:8000/api/chat \
  -H "Authorization: Bearer <your-token>" \
  -H "Content-Type: application/json" \
  -d '{"model": "llama3", "messages": [{"role": "user", "content": "hi"}]}'
```

The `tokens` table is created and kept in sync with the entity definition
automatically at startup (SeaORM entity-first schema sync), so no manual DDL is
required.

### Managing Tokens

The server binary doubles as a token management CLI. It only needs
`DATABASE_URL` (`OLLAMA_URL` is not required), so you can run it inside the
running container:

```sh
# Generate a random 40-character token, store it, and print it
docker exec -it <container> /app/server token gen

# Store a specific token of your choosing
docker exec -it <container> /app/server token add your-secret-token

# List all stored tokens
docker exec -it <container> /app/server token list

# Revoke a token
docker exec -it <container> /app/server token rm your-secret-token
```

The same subcommands work against any database directly, e.g. from an admin
host:

```sh
DATABASE_URL=postgres://user:pass@host:5432/ollama \
  ./ollama-token-api token gen
```

## Contributing

Contributions are highly welcomed! If you wish to contribute to this project,
please follow these steps:

1. Fork this repository using Forgejo
   (https://git.clowdertech.com/clowdertech/ollama-token-api).
2. Create a new feature branch from `master`.
3. Commit your changes following standard conventions.
4. Push the branch to your fork and create a Pull Request.

## License

This project is licensed under the terms of the **Apache License**. See LICENSE
file for full details.

---

_Built with ❤️ by ClowderTech_