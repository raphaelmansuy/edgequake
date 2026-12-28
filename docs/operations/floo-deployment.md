---
title: "Deploy on Floo"
description: "Run the EdgeQuake API as a Floo app with Floo managed PostgreSQL: connect an agent to the Floo MCP server, set the production variables, run migrate, deploy, and check readiness."
---

# Deploy on Floo

This page is for operators who want EdgeQuake hosted for them instead of running their own containers. For a five-minute demo, use the [Docker quickstart](docker-quickstart.md). For self-managed Docker, Kubernetes or bare metal, use [Deployment](deployment.md).

[Floo](https://getfloo.com) runs production web apps for agents: hosting, managed PostgreSQL, sign-in, scheduled jobs, storage, secrets and logs, all managed through its MCP server and API. An agent connected to Floo creates the EdgeQuake app, points it at Floo managed PostgreSQL, sets the production variables from [Deployment](deployment.md#settings-every-production-deployment-needs), runs `migrate`, deploys, and watches the deploy and the logs until the API answers `/ready`.

## What runs where

| Part | On Floo |
|------|---------|
| API (port 8080) | A Floo app built from this repository, or from a fork that carries your configuration |
| PostgreSQL | A Floo managed PostgreSQL database; its connection string becomes `DATABASE_URL` |
| `migrate` | Run once against the Floo database before the API serves traffic, as in every other topology |
| Web UI (port 3000) | A second Floo app, or your existing proxy in front of the API app |
| LLM provider | Unchanged. Set the provider variables or save a Connection in the UI |

The topology is the same as [Deployment](deployment.md#the-topology). Only the packaging changes: Floo runs the processes and the database, and an agent drives the setup through the Floo MCP tools (`create_app`, `set_env_var`, `create_deploy`, `get_app_status`, `get_logs`).

## Before you start

- A Floo account. Connect your agent to the Floo MCP server at `https://api.getfloo.com/mcp` (OAuth sign-in, or an `Authorization: Bearer` header with a Floo API key in `FLOO_KEY` for headless agents). See the [Floo MCP guide](https://getfloo.com/docs/guides/mcp).
- EdgeQuake needs PostgreSQL 16 or newer with the `vector` (pgvector) and `age` (Apache AGE) extensions, as in [Deployment](deployment.md#prerequisites). On the Floo database, create them as a superuser before the first `migrate`, exactly as in the binary install:

```sql
CREATE EXTENSION IF NOT EXISTS vector;
CREATE EXTENSION IF NOT EXISTS age;
CREATE EXTENSION IF NOT EXISTS pg_trgm;
```

If the extensions cannot be created on your Floo database, stop here and use one of the self-managed options in [Deployment](deployment.md#choose-a-deployment-option) with your own PostgreSQL instead.

- An LLM provider key, for example `OPENAI_API_KEY`.

## Step 1: Create the app and the database

Ask the connected agent to create the app from this repository and a managed PostgreSQL database for it, then set `DATABASE_URL` to the database connection string. Pin the EdgeQuake release you deploy, the same way the Docker options pin `EDGEQUAKE_VERSION`.

## Step 2: Set the production variables

Set these as app secrets with `set_env_var`. They are the same settings every production deployment needs:

| Variable | Value on Floo |
|----------|---------------|
| `DATABASE_URL` | The Floo managed PostgreSQL connection string |
| `EDGEQUAKE_AUTH_ENABLED` | `true` |
| `EDGEQUAKE_DEV_MODE` | `false` |
| `JWT_SECRET` | 32 or more random bytes, for example `openssl rand -hex 32` |
| `EDGEQUAKE_CORS_ORIGINS` | The origin of the web UI that calls the API |
| `EDGEQUAKE_BOOTSTRAP_ADMIN_PASSWORD` | A long, unique password for the first admin |
| `EDGEQUAKE_SECRETS_KEY` | Set it, and back it up. Losing it makes stored provider keys unreadable |
| `EDGEQUAKE_SCHEMA_GATE` | `wait`, so the API answers `/live` and returns 503 on `/ready` until `migrate` has run |
| Provider keys | For example `OPENAI_API_KEY`, or save them as Connections in the UI after the first boot |

## Step 3: Run migrate, then deploy

Run the one-shot migration against the Floo database before the first deploy serves traffic:

```bash
DATABASE_URL="<floo-postgres-connection-string>" edgequake migrate
```

Then deploy with `create_deploy` and follow it with `get_app_status` until the deploy is live. If it fails, read the runtime logs with `get_logs` before changing settings.

## Step 4: Check health

Use the same endpoints as every other deployment:

| Endpoint | Meaning |
|----------|---------|
| `GET /live` | The process is up |
| `GET /ready` | The API can take traffic. Returns 200, or 503 with blockers |
| `GET /health` | Component status, schema and `security_posture` |

Run through the [security checklist](deployment.md#security-checklist) before exposing the app. TLS, backups and log review are covered there and in [Monitoring](monitoring.md); on Floo, database backups and runtime logs are managed from the same app, and provider keys stay in app secrets, never in the repository.

## See also

- [Deployment](deployment.md) for the self-managed topologies and the full settings list
- [Docker deployment options](docker-deployment-options.md) for the Compose layouts
- [Configuration](configuration.md) and the [env reference](env-reference.md)
- [Floo MCP guide](https://getfloo.com/docs/guides/mcp) for connecting an agent to Floo
