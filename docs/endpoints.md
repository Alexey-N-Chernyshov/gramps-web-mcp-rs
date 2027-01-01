# Endpoints

Every HTTP route the server exposes when `MCP_TRANSPORT=http`.

## Always present

| Path      | Method            | Auth                                                                                                                                   | Purpose                       |
| --------- | ----------------- | -------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------- |
| `/mcp`    | GET, POST, DELETE | Bearer token — static `MCP_AUTH_TOKEN`, or a per-user OAuth access token when `MCP_OAUTH_ENABLED=true`; none if neither is configured. | MCP Streamable HTTP endpoint. |
| `/health` | GET               | none                                                                                                                                   | Liveness check; returns `ok`. |

## OAuth mode only (`MCP_OAUTH_ENABLED=true`)

Where these mount depends on the path component of `MCP_OAUTH_PUBLIC_URL`. `/mcp` itself is always at `/mcp`, regardless of the issuer path.

### Bare-root issuer, e.g. `MCP_OAUTH_PUBLIC_URL=https://gramps-mcp.example.com`

| Path                                      | Method    | Auth                 | Purpose                                                                           |
| ----------------------------------------- | --------- | -------------------- | --------------------------------------------------------------------------------- |
| `/.well-known/oauth-protected-resource`   | GET       | none                 | RFC 9728 protected-resource metadata.                                             |
| `/.well-known/oauth-authorization-server` | GET       | none                 | RFC 8414 authorization-server metadata.                                           |
| `/register`                               | POST      | none                 | RFC 7591 dynamic client registration.                                             |
| `/authorize`                              | GET, POST | none                 | Login form: the user signs in with their own Gramps Web account.                  |
| `/token`                                  | POST      | none (PKCE-verified) | Exchanges an authorization code, or rotates a refresh token, for an access token. |

### Path-based issuer, e.g. `MCP_OAUTH_PUBLIC_URL=https://gramps.example.com/mcp` (shared host with Gramps Web itself)

| Path                                          | Method    | Auth                 | Purpose                                                                                                                                                                                                           |
| --------------------------------------------- | --------- | -------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/.well-known/oauth-protected-resource/mcp`   | GET       | none                 | Protected-resource metadata, at the RFC 8414/9728 path-aware location: the `.well-known` segment sits at the host root, with the issuer's own path appended after it — never nested under `/mcp/.well-known/...`. |
| `/.well-known/oauth-authorization-server/mcp` | GET       | none                 | Authorization-server metadata, same path-aware placement.                                                                                                                                                         |
| `/mcp/register`                               | POST      | none                 | Dynamic client registration.                                                                                                                                                                                      |
| `/mcp/authorize`                              | GET, POST | none                 | Login form.                                                                                                                                                                                                       |
| `/mcp/token`                                  | POST      | none (PKCE-verified) | Token exchange / refresh.                                                                                                                                                                                         |

## Upload links

Present when the server knows its own public URL (`MCP_PUBLIC_URL`, or `MCP_OAUTH_PUBLIC_URL` in OAuth mode) and `GRAMPS_READONLY` is off. Otherwise the route does not exist and the two tools below are not published.

| Path               | Method | Auth                                            | Purpose                                                                                                                                                                       |
| ------------------ | ------ | ----------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `/upload/{ticket}` | PUT    | none — the ticket in the path is the credential | Takes the raw bytes of a file as the request body and stores them as a media record (or replaces the file of an existing one), as the Gramps Web user who asked for the link. |

Like the OAuth routes, it is mounted under the path of the public URL: with `https://gramps.example.com/mcp` the route is `/mcp/upload/{ticket}`, which the `/mcp(/.*)?` proxy rule of the [shared host path](setup-server-public.md#shared-host-path) layout already covers.

How it is used:

1. The `create_upload_link` tool (optional `description`, `mime`, `is_private`, or `replace_handle`) returns `url`, `ticket`, `expires_at`, `max_bytes` and a `curl` command.
2. The client sends the file: `curl -sS -T /path/to/file '<url>'`. The request's `Content-Type` is ignored; the MIME type is the one given to `create_upload_link`, cross-checked against the content, or detected from it. A type whose files always start with a signature (JPEG, PNG, GIF, WebP, TIFF, BMP, PDF) is refused when the content has none: an error message saved as `scan.pdf` is not stored as a PDF.
3. The response is JSON: `handle`, `gramps_id`, `mime`, `size_bytes`, `md5`, `sha256`. If it was lost, the `get_upload_status` tool gives it again: `pending`, `uploading`, `done`, `failed` (with the reason) or `expired`.

| Status        | Meaning                                                                                                                      | Ticket    |
| ------------- | ---------------------------------------------------------------------------------------------------------------------------- | --------- |
| `201` / `200` | Stored: a new media record / the file of `replace_handle` replaced.                                                          | used      |
| `400`         | Empty body, or the connection was cut before the whole file arrived.                                                         | used      |
| `400` / `403` | `Host` header missing or unusable (`400`); `Host` or `Origin` header not allowed (`403`) — the same checks as `/mcp`.        | untouched |
| `401`         | The session that created the link can no longer sign in to Gramps Web (see [security.md](security.md#upload-links)).         | used      |
| `404`         | Unknown ticket.                                                                                                              | —         |
| `405`         | Any method but `PUT`.                                                                                                        | untouched |
| `408`         | Nothing arrived for 30 seconds, or the whole file did not arrive within 10 minutes.                                          | used      |
| `409`         | The link was already used.                                                                                                   | —         |
| `410`         | The link has expired.                                                                                                        | —         |
| `413`         | Larger than `MCP_MAX_MEDIA_BYTES`.                                                                                           | used      |
| `422`         | The content does not match the declared `mime`.                                                                              | used      |
| `502`         | Gramps Web refused or failed the write.                                                                                      | used      |
| `503`         | The server is already receiving as many uploads as it takes at once. `Retry-After` says when to send the same request again. | untouched |
| `504`         | Gramps Web did not answer within 5 minutes. The error says whether the file may have been written.                           | used      |

Every answer in this table is JSON; an error is `{"error": "..."}` and says what was written and what to do next. Requests that never reach the route are answered as anywhere else on this server, without JSON: one the HTTP layer cannot parse, a path that is not exactly `/upload/{ticket}` (an empty `404`), a CORS preflight, and whatever a reverse proxy answers by itself.

A link works for one request: any request that presents a valid ticket uses it up, whatever happens next, and a retry needs a new link. The exceptions are the rows marked "untouched" — in particular `503`, where the same link still works a few seconds later.

Limits: a link lasts 10 minutes; its outcome can be read for about an hour after that; a Gramps Web user can hold 10 links that are still waiting for their file (100 for the whole server); a user can have 2 uploads in flight and the server 3, each held in memory until Gramps Web has taken it, and one more is answered `503` at once. All of this lives in memory only: a restart forgets every link and every outcome.

Behind a reverse proxy, the proxy's own body size limit applies before this server's. nginx allows 1 MB by default (`client_max_body_size`) and answers `413` itself, with an HTML page; the request never reaches this server, so the link is not used up. Allow at least `MCP_MAX_MEDIA_BYTES` on the upload path. The official Gramps Web Let's Encrypt setup usually raises this limit for Gramps Web's own uploads — check that it applies to this server's host as well.

## Token lifetimes

- **Authorization code:** 60 seconds, single use.
- **Access token:** 15 minutes.
- **Refresh token:** rotates on every use (old one stops working immediately, OAuth 2.1-style); has no fixed expiry of its own. The underlying Gramps Web refresh token it's tied to doesn't expire on its own by default either (`JWT_REFRESH_TOKEN_EXPIRES=False` in `gramps-web-api`) — it dies only when Gramps Web rejects it: the user's account was deleted or disabled, or Gramps Web's `SECRET_KEY` changed. See [security.md](security.md#oauth-details) for what each of those actually does.
