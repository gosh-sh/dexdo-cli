# Host preparation

The playbook prepares a machine and configures a seller gateway on it. The
seller's full path -- from the wallet binding to an offer on the book -- is in
[seller guide](../../docs/seller/seller-guide.md).

Before the first SSH connection from the controller, obtain the seller host's
SSH host-key fingerprint from the provider console or server administrator.
Connect to the host and port in the inventory and accept the key only after
the fingerprint matches.

## Boundaries

| layer | who does it | what |
|---|---|---|
| the machine | the playbook | packages, python, directories and permissions, presence of supervisord |
| gateway configuration | the playbook | `.env`, `policy.json`, `models.json`, the binary, the manifest, the unit, startup |
| money | by hand on the node | `server.sh notes`, `provision` |

The playbook does not cross to the other side of the gateway: inference is
deployed by its own route, and the boundary runs along `127.0.0.1` -- the gateway
talks to it as to any upstream.

Notes and the market are irreversible spending: a note takes its nominal plus
250 SHELL out of the wallet, whereas ansible is built on convergence, "make it
look like this". The single exception: `market.yml` calls `provision`, but only
with `seller_gateway_allow_bringup=true` and fewer offers in `state/` than
`seller_gateway_offer_count`, and then only for the missing ones.

Gateway configuration, by contrast, belongs here: these are templates, and
filling values into them on the node is exactly what ansible is for. The route
this replaced required copying the whole directory to every machine, after
which the copies drifted apart.

## Groups

| group | who | what for |
|---|---|---|
| `gateway` | machines with a seller gateway | the `seller_gateway` role |
| `gateway_extra` | a second or later gateway on the same machine | excluded from the first play |

Inference is not mentioned in the inventory: it is deployed separately. The
machine is usually the same one anyway -- the gateway reaches its upstream over
`127.0.0.1`, so the provider key never leaves it. `gateway_extra` is for when a
machine carries several gateways: ansible applies a role once per host, so a
second gateway is a second name for the same machine, and there is nothing to
prepare on it twice.

For supervisord, each inventory alias gets its own program name by default:
`dexdo-seller-<inventory_hostname>`. Its configuration filename uses that same
name (`.conf`, or `.ini` under `/etc/supervisord.d`); `.env` and process control
use the name too. Give instances on one physical host different inventory
aliases, deployment directories and gateway ports. An explicit
`seller_gateway_supervisor_program` overrides the default and must also be
unique on that host; names accept only letters, digits, `_` and `-`.
Supervisord updates apply only to the selected program.

Existing deployments using `dexdo-seller` should keep
`seller_gateway_supervisor_program: dexdo-seller` until a planned migration.
The role does not remove or stop legacy programs automatically. Before adopting
the new name, arrange a safe shutdown of the old instance and remove its old
supervisord config manually; leaving both configurations can start two programs
against the same state. Do not migrate while a buyer is being served.

Keep inventories containing real SSH hosts and host variables local and outside
Git. Only sanitized `*.example.yml` / `*.example.yaml` inventories belong in the
repository; copy an example to a private inventory before filling it in.

The inventory is YAML, not INI: INI coerces everything to strings, so
`supervisor_install: false` arrives from there as a non-empty string, which is
to say as true.

## The seller gateway

```
mkdir -p -m 0700 "$HOME/.config/dexdo-seller/host_vars"
cp inventory.example.yml "$HOME/.config/dexdo-seller/inventory.yml"
cp host_vars/infer-1.yml.example "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
ansible-vault encrypt "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
ansible-vault edit "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
```

Edit the inventory to select your host. Set the provider key, model and release
tag in the encrypted host file. From the kit directory, run
`ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml --limit infer-1 --ask-vault-pass`.

Choose the CLI installation source with `seller_gateway_cli_source`:

- `local`: set `seller_gateway_dexdo_bin` and `seller_gateway_manifest_file`
  to readable files on the Ansible controller (prefer absolute paths). The
  binary must match the target OS and architecture, and the manifest must match
  `seller_gateway_network`. No release is downloaded and the role does not build
  the CLI. Missing files fail before gateway configuration is uploaded.
- `release`: set `seller_gateway_dexdo_version` to the release tag of the kit.
  The role downloads the target platform's archive into
  `seller_gateway_release_cache` on the controller and verifies its SHA256SUMS.
  Public releases include the mainnet manifest. For another network supply its
  manifest on the controller with `seller_gateway_manifest_file`. This setting
  also overrides an archived manifest. Existing inventories can keep an operator-supplied
  `roles/seller_gateway/files/manifest/<network>.manifest.json` as a fallback.
  An explicitly selected `release` ignores
  `seller_gateway_dexdo_bin`.

If no source is specified, a nonempty `seller_gateway_dexdo_bin` selects `local`
for compatibility with existing inventories; otherwise the source is `release`.

### Upgrading an existing release inventory

Previously, omitting `seller_gateway_dexdo_version` selected `latest`.
Release mode now stops before uploading gateway configuration if that setting
is missing. Before running the new playbook, edit the vaulted host variables
and set `seller_gateway_dexdo_version` to the release tag of the kit you
downloaded. To keep following the latest published CLI on each run, set
`seller_gateway_dexdo_version: latest` explicitly. A newer binary can require a
newer playbook. Local-binary installations can keep their existing settings.

### Applying configuration changes

Rendering the configuration **does not restart** the seller: `policy.json` is
read once at startup, and a restart drops live gRPC connections, sending a buyer
mid-stream into their own `dead_gateway` policy. The role reports the mismatch
and stops. When a restart is wanted:

```
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml --limit infer-1 --ask-vault-pass -e seller_gateway_allow_restart=true
```

Even then it refuses if something is connected to the gateway's port; to lift
that, `-e seller_gateway_restart_requires_idle=false`.

Optional seller metrics are disabled by default. See
[seller observability](../../docs/seller/seller-observability.md) for the OTLP/gRPC
configuration, Collector example and alert semantics. Metrics auth headers
belong in vaulted `seller_gateway_metrics_headers`, never supervisor config.

Logging defaults to `info`. Set `seller_gateway_rust_log` in host variables
(for example `"warn,dexdo=debug"`) to override the `RUST_LOG` value rendered in
`.env`. Restart the seller to apply a changed logging filter.

Per-deal upstream request concurrency defaults to `16`, preserving the prior
`server.sh` launch setting. Set `seller_gateway_max_concurrent_requests_per_deal`
to another positive integer in host variables to change it. Ansible passes that
value as `--max-concurrent-requests-per-deal`; restart the seller to apply a
changed value.

Automatic sequential AON replenishment is **off by default**. To authorize new
provisions after a deal has used its full volume and settled normally, set:

```yaml
seller_gateway_auto_replenish: 1
seller_gateway_offer_count: 1
seller_gateway_all_or_none: 1
seller_gateway_subscription: 0
seller_gateway_nonce: auto
```

This renders `AUTO_REPLENISH=1` in `.env`; restart to apply it. Foreground manual
use also accepts `./server.sh run --auto-replenish`. Unmanaged `start` accepts the
same flag; for a supervisor-managed `start`, set the `.env` option instead.
The existing market must already be AON and match the configured price and volume.
Set `seller_gateway_max_ticks` to at least 2: a one-tick probe-only deal has no
cumulative claim proving full use, so this automatic mode rejects it.
The wrapper waits for natural seller exit, reads `settlement-receipt --json`, and
creates a new TokenContract using the same note and configured terms. It never
stops an active buyer to provision, and never renews a partial, disputed, burned,
reclaimed or unproven settlement. Its full-use test is a cumulative on-chain
claim reaching the deal volume, followed by `StreamStopped`; this does not assert
that every claimed token was finalized or paid. The receipt must also show the
old account inactive; an inconsistent or lagging account view stops the cycle.

`logs/replenish.log` contains lifecycle and provisioning diagnostics; seller output
stays in `logs/seller.log`. `state/auto-replenish/` retains live term snapshots,
predecessor manifests, provision outputs and the durable next-nonce journal.
Keep that directory and all CLI recovery files on restart. The first enabled run
needs the original TokenContract still readable to cache its on-chain tick size;
an already destroyed TC without that snapshot cannot be renewed automatically.
An ambiguous provision retains its exact nonce. Recovery only retries a matching
active target identified by the CLI's durable handle; otherwise it stops for the
operator rather than risking a second deployment. Configuration changes while an
intent is unresolved are refused. A safety refusal exits cleanly so supervisord
does not keep spending through automatic restarts.
Unreadable or lagging receipts and insufficient funds stop for operator action,
keeping the recovery state intact.

Normal provision checks still require sufficient trading funds and physical gas
on the note. Archived receipts cannot always prove the seller's note credit; the
provision preflight checks available funds. Without optional collection, proceeds
stay on the seller note. The mode never tops up gas and supports one sequential
AON offer, not replenishment of a batch.

Optional surplus collection uses a separate PrivateNote:

```yaml
seller_gateway_profit_note_addr: '0000000000000000000000000000000000000000000000000000000000000004::<64-hex-note-account>'
```

The default is empty: all proceeds stay on the seller note. A configured address
renders `PROFIT_NOTE_ADDR` and requires automatic replenishment. After a fully
used, normally settled deal, the wrapper reads both notes' **trading** balances
twice and requires agreeing, active, idle readings and clear sender transfer
gates. It keeps the old deal's exact `SellerBondFunded.amount` on the seller note
for the next offer and transfers only the surplus. Physical ECC[2] gas is not
moved. The CLI's `note transfer --to` is a destination balance target, so the
wrapper freezes the receiver's observed balance plus surplus as an exact SHELL
decimal, not a floating-point amount.

Use this receiver for accumulation only while automation runs. The seller note
must also be exclusively managed by this wrapper: **stop automation and other
writers before debiting either note**, including rare collection-note withdrawals.
The existing transfer command cannot atomically cap the send or guarantee a
source reserve against concurrent debits. Concurrent receiver credits can reduce
the CLI shortfall; if the sender then does not reach the exact planned reserve,
confirmation stops for operator action instead of inferring a completed sweep.

The transfer plan is persisted before launch. A launched transfer is never
automatically resent, even after an ambiguous failure: restart only checks that
the destination target was reached, the sender equals its planned reserve and busy operations
have cleared. Otherwise it stops for operator action with the original plan.
A confirmed collection checkpoint prevents a second sweep after a crash. Change
the collection address only at a valid serving checkpoint, with no unresolved
transfer or provision. Existing serving journals can adopt or disable collection
without deleting recovery files. Only the matching sender key is read from the
existing pool and passed in a temporary mode-0600 file, removed on normal exit or
handled signals; it is never placed in arguments, logs or the journal.

`server.sh` runs with root permissions to match the supervisord seller and its
state files. When called by an ordinary user (including `status`, `logs` and
`restart`), it re-executes through `sudo` before reading `.env` or secrets. The
user must have sudo access; an unavailable or rejected sudo command fails
without running seller operations. File permissions are not relaxed.

The role does not touch the note pool, it only keeps `state/pn_pool.json` at
0600. Inside is the note's secret key, and it is the only one: lose the file and
the note is lost with everything in it. Backups are made by hand.

## What the playbook does not do

**It does not touch the GPU or the driver.** That is the other side of the
boundary, and there is a check over there, tied to the version that is actually
required. A second, looser check here would only let through nodes that get
rejected later anyway.

**It does not restart supervisord** -- other processes may already be running
under it, and a restart would kill them all. It installs supervisord only if
there is none at all and if `supervisor_install` in the inventory allows it.

The order of the roles matters: `supervisor` runs before `seller_gateway`, so
`supervisor_install=true` on a systemd machine installs supervisord first and
`seller_gateway_process_manager: auto` then picks it -- the systemd branch is
never reached. If systemd is wanted, set `supervisor_install: false` for that
host.

## What has been verified

Verified on live hardware: the supervisord branch end to end -- the gateway
deployed by the role and `market.json` in place. The current CLI reports six
[stages in `gateway-check`](../../docs/seller/seller-guide.md#verify-the-seller-from-both-sides).

Not verified: the systemd branch, the `market.yml` step as a whole (that
provisioning was done by hand before the step existed) and the `base` role on a
machine where nothing exists yet.

### Optional TokenContract gas top-up

`server.sh run/start --auto-topup` enables a maintenance loop owned by the seller
wrapper. For a managed seller, set the option through inventory instead:

```yaml
seller_gateway_auto_topup: 1
seller_gateway_tvm_sdk_version: 3.1.0.an
seller_gateway_auto_topup_interval_seconds: 30
seller_gateway_auto_topup_threshold_shell: "0.1" # example; choose for this deployment
seller_gateway_auto_topup_note_reserve_shell: "10" # choose the protected reserve explicitly
```

The threshold and reserve above are examples, not sufficient gas recommendations.
The feature is disabled by default; an enabled instance requires an explicit
positive TC threshold and a nonnegative note reserve, both in SHELL.
Ansible installs `bin/tvm-cli` from the specified TVM SDK release and three ABIs
under `state/abi`. ABI controller paths can be overridden with
`seller_gateway_topup_token_contract_abi`, `seller_gateway_topup_private_note_abi`
and `seller_gateway_topup_root_model_abi`. No cron job, timer, or additional
supervisor program is installed.

The helper proactively checks current on-chain TC balances, without reading the
seller log or waiting for a rejected operation. If a TC balance is strictly below
`seller_gateway_auto_topup_threshold_shell`, the target is ten times that threshold,
and only the difference is sent from the owning note's ECC[2] gas pocket.
For example, an explicitly selected threshold of 0.1 SHELL and a current reserve
of 0.08 SHELL cause a transfer of 0.92 SHELL, targeting 1 SHELL before further use.
At or above the threshold no transfer is sent. Contract operation charges are not
copied into this script or inferred from errors.

The loop waits the configured interval **after** a full scan, so actual time
between checks exceeds 30 seconds at the default. When choosing the threshold,
account for the sum of possible operations until funding actually arrives: scan
and network time, the interval, and transfer confirmation time. No universal
threshold is guaranteed sufficient. Inspect the deployed contract generation;
`contracts/airegistry/modifiers/modifiers.sol` defines operation charges, while
`crates/core/src/params.rs` carries the CLI equivalents. The TokenContract ABI's
`getConfig` does not expose those charges.

Retired handles, unavailable state, owner/code-generation mismatches and insufficient
note reserves refuse funding. The note's reserve check is a fresh preflight, not
an on-chain lock against simultaneous manual sends or another seller sharing it.

The note key is resolved from the existing owner-only `state/pn_pool.json` and
written to a temporary owner-only signer file only during the TVM call; never put
it in inventory. No key or RPC response is logged. Restart the seller to pick up
changes. Read `logs/auto-topup.log` for maintenance diagnostics.

Read-only preview (run with the same owner as the seller):

```bash
sudo bash -c 'set -a; source ./.env; set +a; export DEXDO_MANIFEST="$PWD/manifest/$NETWORK.manifest.json"; python3 ./auto-topup.py "$PWD" --dry-run --once'
```

Before every money command the helper persists `state/auto-topup/pending.json`.
An uncertain result blocks further automatic sends. Root execution alone or an
unrelated TC balance increase does not confirm funding: the exact finalized
transaction, outgoing ECC[2] transfer to the expected TC, and its finalized arrival
must be visible in chain history. A crash before saving the receipt may require
operator reconciliation; preserve the journal rather than deleting it to retry.
Unavailable history therefore fails closed. No recovery files belonging to the
seller are changed, and funding failure does not stop or restart the seller.
