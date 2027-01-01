# Documentation

## Getting started

- [Quickstart](https://github.com/Alexey-N-Chernyshov/gramps-web-mcp-rs/wiki/Quickstart) (wiki) — no Gramps Web yet? Start here (5 minutes, Docker).
- [Choosing a setup](choose-setup.md) — decide between local, LAN/VPN, and public hosting.

## How-to guides

- [Local setup (stdio)](setup-local.md) — AI client and Gramps Web on the same machine.
- [LAN / VPN setup (HTTP)](setup-server-lan.md) — Gramps Web on a home server, reachable via LAN or VPN.
- [Public server setup (HTTPS)](setup-server-public.md) — Gramps Web exposed to the internet via reverse proxy.

## Reference

- [Configuration](configuration.md) — environment variables.
- [Endpoints](endpoints.md) — every HTTP route the server exposes.
- [Gramps Web roles](roles.md) — role permissions and the minimum role per tool group.
- [`create_records`](create-records.md) — several linked records in one transaction, safe to repeat: input, statuses, limits.
- Tool reference — coming soon.

## Explanation

- [Alternatives](https://github.com/Alexey-N-Chernyshov/gramps-web-mcp-rs/wiki/Alternatives) (wiki) — how this compares to other options.
- [Security](security.md) — auth modes, network exposure, OAuth storage key.
- Design decisions (wiki) — coming soon.
