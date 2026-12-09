# Local collector

The full guide is [local collector setup](docs/getting-started/local-collector.md).
It covers dependencies, local D1, agent hooks, credentials and verification.

The launchers accept an inherited `GENTLY_TOKEN` from any authorized secret
provider. Preflight before unlocking credentials:

```sh
./scripts/collector-local --check
```

Then, in a foreground process with the token inherited:

```sh
./scripts/collector-local
```

For the separately installed macOS helper, wrap it explicitly:

```sh
agent-secrets run gently -- ./scripts/collector-local
```

With the helper's login broker unlocked (`agent-secrets unlock`, once per
login) this prompts for nothing. The `gently` profile may also hold
`GENTLY_READER_IDENTITY`, a vault-held software reader the launcher hands to
the serving exporter as a private descriptor, so raw queries do not prompt per
request. Because that identity stays unlocked in the serving exporter's memory,
any same-user process allowed to talk to `query.sock` can request raw
decryption without a per-query hardware prompt (each broker decryption is
audited with the calling peer's PID in `export.log`); prefer a Secure Enclave
identity via `GENTLY_BROKER_IDENTITY` if you want per-query biometric approval.
See [encrypted raw values](docs/guides/encrypted-raw-values.md).

Leave the terminal open and stop with Ctrl+C. To attach an exporter to an
already-running collector, preflight `./scripts/export-local --check`, then
run `./scripts/export-local` through the same provider.

The default local tenant/device is `personal`/`local`. The local launcher
enables `--serve-queries` on Unix so tokenless CLI and MCP processes can run
read-only queries through the watcher's owner-only `query.sock` without copying
the bearer token. For Cloudflare, follow the
[quick start](docs/getting-started/quickstart.md). Raw encryption is a separate
[device enrollment workflow](docs/guides/encrypted-raw-values.md).
