![devops center](images/devops.png)

# Devops Center

A single-binary interactive Kubernetes console for day-to-day devops work — pick a
context, walk into a namespace, look at pods / logs / views, without retyping
`kubectl` every time. The UI is inspired by
[pwncat](https://github.com/calebstewart/pwncat).

> **Status:** rewritten from Python to Rust. The original Python implementation
> has been removed; see [`migration.md`](migration.md) for the history and
> rationale.

## Install (Rust)

**From a release:** download the archive for your platform from the
[Releases](../../releases) page, verify the `.sha256`, and put `devopscenter` on
your `PATH`.

**From source** (needs a stable Rust toolchain, see `rust-toolchain.toml`):

```bash
cargo install --path .
# or, without installing:
cargo run --release --
```

## Before you start

Put your kubeconfig files under `~/.kube/` (any filename — the tool scans the
directory recursively and skips anything under a `*cache*` path):

```
~/.kube/config
~/.kube/config_staging
~/.kube/some-team/config
```

Every context in every file is registered, each with its own client.

## Use

### Interactive

```bash
devopscenter
```

Prompt ladder: `kube` → pick a context → `ns` / `search` / `views`.
`ns <name>` walks into a namespace (`pods`, `logs <p>.<c>` [`-p`/`--previous` for
a crashed container's last log], `exec <p>.<c> <cmd…>`, `delete <p>.<c>`,
`describe <p>`, `events`, `rollout <deployment>`, `summary`). `help`/`h` lists
the current level's commands; `exit` or Ctrl-D leaves it; Tab completes.
History is kept in `~/.local/share/devopscenter/history.txt`.

Debugging shortcuts: `pods --unhealthy` (or `-u`) filters to only broken pods
(crash looping, pending, failed) in the current namespace; `summary` gives a
one-shot health rollup of the namespace before you drill in.

### Non-interactive (scripting)

```bash
devopscenter contexts
devopscenter ns   --context prod list
devopscenter ns   --context prod create my-namespace
devopscenter pods --context prod --namespace default
devopscenter pods --context prod --namespace default api    # filter by name substring
devopscenter pods --context prod --namespace default --unhealthy   # only broken pods
devopscenter logs --context prod --namespace default 0.0
devopscenter logs --context prod --namespace default 0.0 --previous  # last crashed instance
devopscenter describe --context prod --namespace default 0.0
devopscenter events --context prod --namespace default
devopscenter rollout --context prod --namespace default my-deployment
devopscenter summary --context prod --namespace default
devopscenter search --context prod payments
devopscenter view --context prod usage            # deploy|stateful|hpa|pvc|resources|usage|ingress|nodes
devopscenter view --context prod describe-node my-node-name
```

Add `--output json` to any of the above for machine-readable output.

## MCP server

`devopscenter mcp` exposes the commands as [MCP](https://modelcontextprotocol.io)
tools for agents and programs. It is **read-only** unless you say otherwise.

```bash
devopscenter mcp                                     # stdio, all contexts, read-only
devopscenter mcp --context staging --allow-write     # one context, create/delete enabled

# Streamable HTTP at http://127.0.0.1:8080/mcp
export DEVOPSCENTER_MCP_TOKEN="$(openssl rand -hex 32)"
devopscenter mcp --http :8080 --context staging
```

Client configuration (stdio):

```json
{
  "mcpServers": {
    "devopscenter": {
      "command": "devopscenter",
      "args": ["mcp", "--context", "staging"]
    }
  }
}
```

HTTP clients send `Authorization: Bearer <token>`.

| Flag | Effect |
|---|---|
| `--context <name>` | Expose only this context (repeatable). Required with `--http` |
| `--allow-write` | Adds `create_namespace`, `delete_namespace`, `delete_pod` |
| `--allow-exec` | Adds `exec` (not included in `--allow-write`) |
| `--http <addr>` | `ip:port`, or `:port` for loopback. Needs `DEVOPSCENTER_MCP_TOKEN` (32+ characters) |
| `--allowed-host <host>` | Extra accepted `Host`/`Origin` host, for a proxy or DNS name |

Pods are named exactly; the `0.0` list positions of the REPL are not accepted.
Limits: 90 s per call, 256 KiB per result, 500 log lines per container by
default. Every call writes an `audit` line to stderr; changes and `exec` also
write an `outcome=started` line first.

### Before exposing it

- There is no TLS. Put a TLS proxy in front of anything that is not loopback,
  and pass `--allowed-host` with the name clients use (also needed when binding
  `0.0.0.0`).
- Anyone holding the token has every permission your kubeconfig user has on the
  exposed contexts, including delete and exec if enabled. Prefer a
  least-privilege kubeconfig.
- Read-only is not harmless: logs, ConfigMaps, events and pod annotations can
  contain secrets. `secret` itself returns only key names and lengths.
- `--allow-exec` can read anything the container can, including mounted Secrets.
- Logs and event messages are untrusted text that may carry instructions aimed
  at an agent. Be careful combining that with write or exec.
- `warnings` and `whois` skip namespaces they cannot read, so "permission
  denied" there looks like "nothing found". `search` and multi-pod `logs` mark
  such results `[incomplete: ...]`.
- `exec` output over the limit disconnects the command and reports an error;
  it may have been interrupted.
- There is no rate limiting; the cluster-wide tools query everything.

## Screenshots (from the original Python UI — Rust output is equivalent)

| Contexts | Commands in a context | Namespaces |
|---|---|---|
| ![contexts](images/contexts.png) | ![commands](images/commands_in_context.png) | ![namespaces](images/namespaces.png) |

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md).
