# Snowflake Connector

Kestrel connects to Snowflake through its SQL REST API (`/api/v2/statements`) using the shared
`rustls` + `ring` HTTP stack. Snowflake connections expose the SQL console, explorer
database/schema/table/column browsing, read-only mode, query cancellation, and Copilot SQL support.

## Connection fields

| Field | Behavior |
| --- | --- |
| **Host** | A Snowflake account identifier such as `myorg-myaccount`, or an explicit `https://` host ending in `.snowflakecomputing.com`. Bare account identifiers are expanded to `<account>.snowflakecomputing.com`. HTTP, URL credentials (`@`), query strings, fragments and paths are rejected. |
| **Port** | Defaults to `443`. |
| **Username** | Snowflake user name for key-pair authentication. |
| **Private key (PEM)** | The private key for key-pair authentication. Paste an unencrypted PKCS#8 or PKCS#1 RSA PEM. The key is stored only in the OS keyring, never in `profiles.json`, logs or error messages. Encrypted keys must be decrypted before saving. |
| **Database** | Optional active database for queries and explorer metadata. Without one, Snowflake uses the user's default namespace; selecting a database in the explorer opens a session scoped to it. |
| **TLS mode** | Snowflake is HTTPS only. `Disable` is rejected. `Prefer` and `VerifyFull` verify the certificate chain and host name; `Require` uses HTTPS without certificate verification. Redirects are never followed. |
| **Token** | With API-token authentication, paste an OAuth access token or a programmatic access token. JWT-shaped tokens are sent as `OAUTH`; opaque tokens are sent as `PROGRAMMATIC_ACCESS_TOKEN`. |

Key-pair authentication uses an RS256 JWT per request with the Snowflake issuer
`<account>.<user>.<fingerprint>`. The fingerprint is the SHA-256 of the public key's
SubjectPublicKeyInfo DER, base64 encoded, matching Snowflake's documented fingerprint. Requests
use the user's default warehouse and role; warehouse and role selection are not configurable yet.

OAuth access tokens and programmatic access tokens share the API-token field. If Snowflake rejects
the inferred token type, the token type can be checked against Snowflake's token documentation.

## Capabilities

- **Explorer**: lists databases with `SHOW DATABASES`, tables and views from
  `INFORMATION_SCHEMA.TABLES` in the active database, and columns from
  `INFORMATION_SCHEMA.COLUMNS`. `INFORMATION_SCHEMA` itself is hidden from the table list.
- **SQL console**: runs one statement per request (`MULTI_STATEMENT_COUNT` is set to 1). A request
  with no timeout gets 120 seconds by default. Results are paged through Snowflake statement
  partitions, capped at 5,000 rows by default (100,000 maximum), with a 64 MiB cap per response
  body.
  Cancellation calls `/api/v2/statements/{handle}/cancel`, including on timeout and disconnect.
- **Types**: decodes Snowflake JSON row sets including `null`, booleans, fixed integers, reals,
  dates/times/timestamps, variants and objects without panicking on malformed rows. Integers that
  do not fit `i64` and non-finite or unparseable numbers stay text.
- **Read-only mode**: Kestrel's Snowflake guard rejects writes, DDL, stage transfers (`PUT`, `GET`,
  `COPY INTO`), procedure execution, session/role changes and `SYSTEM$` functions before any
  network I/O. Snowflake has no session-level read-only switch, so a least-privilege role is the
  server-side backstop. Production connections keep the normal confirmation flow.
- **Copilot**: schema search reads `INFORMATION_SCHEMA.COLUMNS` scoped to
  `CURRENT_DATABASE()` and fails closed without an active database. Three-part names, stage
  references and `SYSTEM$` functions are rejected in metadata-only probes.

## Limitations and deferred items

- Warehouse and role selection are not configurable; the Snowflake user's defaults apply.
- SSH tunnels are not supported yet.
- Inline cell editing, execution plans (`explain`), ER diagrams, `as_sql_admin()`, DataGrip/DBeaver
  importer mapping, bound parameters, routines, sequences and cluster discovery are not supported.
- One statement is executed at a time; scripts must be split by the SQL console.
- Only key-pair, OAuth and programmatic access token authentication are supported. Password
  authentication is not supported.

## Demo mode

The demo workspace includes an in-process Snowflake connection named `warehouse-dev` with
`ANALYTICS.PUBLIC.ORDERS`, `ANALYTICS.PUBLIC.CUSTOMERS`, and `ANALYTICS.PUBLIC.DAILY_METRICS`:

```sh
KESTREL_DEMO_VIEW=snowflake cargo run -p kestrel -- --demo
```

## Testing against a live account

Unit tests need no account. Live tests are opt-in and use environment variables:

```sh
KESTREL_SNOWFLAKE_ACCOUNT=myorg-myaccount \
KESTREL_SNOWFLAKE_USER=KESTREL \
KESTREL_SNOWFLAKE_PRIVATE_KEY_PATH=/path/to/rsa_key.p8 \
KESTREL_SNOWFLAKE_DATABASE=ANALYTICS \
cargo test -p kestrel-provider-snowflake --test live -- --ignored
```

The live tests are read-only: they test connectivity, explorer metadata, `SELECT 1`, and the
client-side read-only guard. The configured user needs access to a warehouse and database.
