# DEX.DO Seller guide

Deploy a seller gateway, fund its note, and publish an offer on the DEX.DO order
book. The gateway authenticates buyers and forwards requests to your existing
model server; buyers connect to the gateway, not directly to the model.

This walkthrough uses the [seller Ansible deployment kit](../../deploy/ansible/README.md)
in `deploy/ansible/` of the public `gosh-sh/dexdo-cli` repository. Take the
repository source from your chosen release tag so the instructions and playbook
come from the same release. For deployment without Ansible, follow the
[manual seller instructions](../../.claude/skills/dexdo-sell-model-for-human/SKILL.md).

## Prepare the machines

You need three roles, which may share a machine:

| Machine | What belongs there |
|---|---|
| Your local machine | `dexdo`, the funding wallet key, note creation and backups |
| Ansible controller | Seller Ansible deployment kit, Ansible, SSH access and vaulted configuration |
| Seller node | The running model, gateway, note pool and persistent seller state |

The playbook supports Debian/Ubuntu and RHEL-family hosts. The node needs
Python 3.10 or newer. The playbook prepares packages
and the gateway; it does not install the model, GPU driver or inference runtime.
Have an OpenAI-compatible model endpoint and its API key ready. In this example
the model listens on `http://127.0.0.1:10201/v1` on the seller node. Know its
exact `/v1/models` identifier. Before funding the note, look up its on-chain
market name in the [ModelRegistry](../registered-models.md).

Provide SSH access with privilege escalation for Ansible. The manual node
commands below use `root@<seller-host>` on port `22`; replace the host and port
consistently. If root SSH is unavailable, arrange a privileged transfer that
creates the pool with mode `0600`. `server.sh` requires root and uses `sudo` when
called as another user. Before running the playbook or copying the pool,
connect with SSH from each machine that will transfer secrets. Compare the
server's host-key fingerprint with the one from the provider console or server
administrator before accepting it into that machine's known_hosts file.

Open the gateway's TCP port in the node firewall and hosting provider. The
example listens on `10100` and advertises public port `10777`. Configure that
mapping, or use the same port for both on a host without port translation.
Use a public address for the advertised host. Loopback, `0.0.0.0` and private
addresses are unsuitable. Both external buyers and the seller node must be able
to reach the advertised host and port. Behind NAT, configure a return path from
the seller node to its public endpoint (for example, hairpin NAT).
After provisioning, the seller checks TLS
and HTTP/2 on that endpoint before it posts the offer. Keep the model endpoint
private. The controller needs release-download access, and the CLI and node
need access to the network selected by their manifest.

## Install the local CLI and select the network

On your local machine:

```bash
curl -fsSL https://github.com/gosh-sh/dexdo-cli/releases/latest/download/install.sh | sh
dexdo doctor
mkdir -p "$HOME/dexdo/mainnet/infer-1"
cd "$HOME/dexdo/mainnet/infer-1"
```

The installer puts `dexdo` in `~/.local/bin`, installs the mainnet manifest at
`~/.dexdo/manifest.json`, and updates your shell PATH. Reload the shell if
needed. `doctor` reads chain health and contract pins without spending money.

The manifest chooses the network and endpoint. Mainnet uses the installed
default manifest. For another network, obtain its manifest and set it explicitly
before running local commands. Give each seller its own working directory
under the selected network. Replace `mainnet/infer-1` throughout with your
network and seller alias.

```bash
export DEXDO_MANIFEST='/absolute/path/to/network.manifest.json'
dexdo doctor
```

Release archives include the mainnet manifest only. Keep the local CLI and node
on the same release where possible. The installer selects latest; to pin the
local version, download its platform archive and verify it against that release's
`SHA256SUMS`. See [CLI installation details](seller-01-prerequisites.md#the-client).

## Budget and deploy the seller note

A note holds two separate balances:

| Balance | Purpose |
|---|---|
| Trading balance, initially the note's nominal | Seller bonds: `2 x price_per_tick` per simultaneously open deal |
| Gas funding, initially 250 SHELL | Contract deployment and transaction costs |

A tick is **1,000,000 billable tokens**. Each request contributes accepted input
and output tokens, excluding cache reads and cache writes and subject to the
deal's billing limits. For example, 600,000 non-cached input tokens and 400,000
output tokens count as one tick when fully charged.
The configuration's tick price is in **SHELL per tick**. A price of `40`
means a bond of `80 SHELL` per open deal regardless of its total number of ticks.
Budget trading funds across all models sharing the note:

```text
required trading balance = sum(2 x tick price x maximum simultaneous deals)
planning balance         = required trading balance x 1.1
```

Round up to a supported nominal: `N100`, `N1000`, `N10000`, `N100000` or
`N1000000` (respectively 100 through 1,000,000 SHELL). At 40 SHELL/tick and ten
open deals, the calculation is `2 x 40 x 10 x 1.1 = 880 SHELL`, so choose
`N1000`. The Hot wallet needs **1,250 SHELL in ECC[2]** for the nominal and
the note's gas funding. It also needs a **native balance of at least
0.507002 vmshell** to pass the wallet funding check. Once deployed, monitor the
note's trading and gas balances separately. See `dexdo note topup --help` for
gas top-ups.

Use a funded Hot wallet on the selected network with a supported
`UpdateCustodianMultisigWallet_v2` code hash and one required confirmation.
A multi-confirmation Vault must first transfer funds to this Hot wallet.
See [Wallets and funds](../wallets-and-funds.md) for the funding steps.
Keep the Hot wallet's private key on your local machine.
`--multisig-private-key` expects a file containing its 32-byte secret as hex.

For a new seller, start in its dedicated working directory with no existing
`state/pn_pool.json`. Deploy appends to an existing pool, and the node uses
the first note in the pool for initial provisioning. If this seller already
has a note, use its existing seller pool. For an unfinished deployment, follow
the recovery steps below.

**With the funded Hot wallet and explicit flags below, running the command
authorizes the payment immediately.** Check the network, wallet and nominal
before running it. Proof generation takes minutes and a submitted payment
cannot be cancelled.

```bash
umask 077
dexdo note deploy \
  --data-dir state \
  --multisig-address '<funding-wallet-address>' \
  --multisig-private-key '/absolute/path/to/wallet.key' \
  --nominal N1000 \
  --pool state/pn_pool.json
chmod 600 state/pn_pool.json
```

For an active wallet binding in this data directory, omit both multisig flags;
see `dexdo wallet --help`. Explicit flags select the spending wallet for that
command. `--non-interactive` makes the CLI fail if it needs input that you
did not supply. Record the full note address printed by the successful deploy
or recovery for the transfer check before copying the pool.

`state/pn_pool.json` contains the note's unique secret key. Keep it at `0600`,
outside Git, and make a secure manual backup before transferring it. Keep and
back up the recovery journal if present while deployment is unresolved: it
contains secret key material and must also remain `0600`. The default journal
is `state/pn_pool.json.recovery.json`; a successful deploy retires it.

If deployment stops after payment, keep its journal and resume on the original
network instead of creating another paid note:

```bash
dexdo note recover --data-dir state \
  --recovery state/pn_pool.json.recovery.json \
  --pool state/pn_pool.json
```

Recovery resumes the paid deployment without another wallet payment and still
needs the original event's historical chain data. If no payment was submitted,
recovery refuses; rerun the original deploy command unchanged.

## Configure Ansible

On the controller, download the source archive for your chosen tag from
[public releases](https://github.com/gosh-sh/dexdo-cli/releases), or clone that
tag (replace `<release-tag>` with its name, for example `vX.Y.Z`):

```bash
git clone --depth 1 --branch '<release-tag>' https://github.com/gosh-sh/dexdo-cli.git
cd dexdo-cli/deploy/ansible
```

The `deploy/ansible/` directory contains `seller.yml`, `ansible.cfg`, `roles/`
and the inventory and host variable examples.
Run all playbook commands from that directory. Keep real inventories and host variables outside
Git. Create a private inventory directory and encrypt the host configuration
before adding its real API key:

```bash
mkdir -p -m 0700 "$HOME/.config/dexdo-seller" "$HOME/.config/dexdo-seller/host_vars"
cp inventory.example.yml "$HOME/.config/dexdo-seller/inventory.yml"
cp host_vars/infer-1.yml.example "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
ansible-vault encrypt "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
ansible-vault edit "$HOME/.config/dexdo-seller/host_vars/infer-1.yml"
```

Replace the inventory contents with your host. Use **YAML**, preserving boolean
types; Ansible finds `host_vars/infer-1.yml` beside this inventory:

```yaml
all:
  vars:
    ansible_python_interpreter: /usr/bin/python3
  children:
    gateway:
      hosts:
        infer-1:
          ansible_host: '<seller-host>'
          ansible_port: 22
          ansible_user: root
          supervisor_install: true
```

Replace the vaulted host file's contents with the following and adapt the model,
key, address and market terms. These terms match the `N1000` budget above:

```yaml
seller_gateway_dir: /opt/dexdo-seller-main
seller_gateway_cli_source: release
seller_gateway_dexdo_version: "<release-tag>"
seller_gateway_network: mainnet

seller_gateway_model_key: qwen38
seller_gateway_served_model: qwen3.8-27b
seller_gateway_frame_model: Qwen3.8-27B-FP8
seller_gateway_tokenizer_family: qwen
seller_gateway_fingerprint_expect: Qwen
seller_gateway_upstream_base_url: http://127.0.0.1:10201/v1
seller_gateway_upstream_api_key: '<your-model-api-key>'

seller_gateway_price_per_tick: 40
seller_gateway_max_ticks: 450
seller_gateway_max_open_deals: 10
seller_gateway_offer_count: 1
seller_gateway_nonce: auto
seller_gateway_subscription: 0
seller_gateway_all_or_none: 0

seller_gateway_listen: 0.0.0.0:10100
seller_gateway_advertise: '<public-host-or-ip>:10777'
```

Replace `<release-tag>` in the vaulted file with the same tag you used to
download or clone the kit. Each playbook run installs that CLI version.
The role verifies the target platform's archive using
`SHA256SUMS` and copies the prebuilt binary; no Rust toolchain is needed.
For another network, set `seller_gateway_network` and
`seller_gateway_manifest_file` to its absolute manifest path on the controller.
See [installation sources](seller-02-ansible.md#the-binary-comes-from-a-release) for local mode.

`served_model` must match the upstream's `/v1/models` identifier. `frame_model`
must match the on-chain market name byte for byte; it can differ from the
upstream name. Set the tokenizer, identity fingerprint and output capability
(`seller_gateway_max_output_tokens`) for your actual model. Keep model identity
verification enabled. Store the real API key only through the vaulted editor.

By default the playbook installs supervisord if absent, and `auto` chooses it
before systemd. For systemd, set `supervisor_install: false` and
`seller_gateway_process_manager: systemd`. An unmanaged process is unsuitable
for unattended selling. Existing supervisord instances are not restarted as a
whole. Each additional gateway on one node needs a separate inventory alias,
directory, gateway port and process-manager name; put its alias in
`gateway_extra` as well as `gateway` to skip repeated host preparation.

## Install, copy the pool, then authorize provisioning

First prepare the node without authorizing market spending:

```bash
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass
```

The first installation creates the gateway directory and its `bin/`, `logs/`,
`manifest/`, `state/` and `secrets/` directories. Without a pool and market it
does not start selling. The role never creates or copies your note pool.

On the local machine, return to this seller's working directory and list the
pool without printing any keys.

```bash
cd "$HOME/dexdo/mainnet/infer-1"
dexdo note list --data-dir state --no-balances
```

Continue only if the list contains **exactly one note** and its full address
matches the one recorded at deployment or recovery. Copying the pool transfers
the private keys of every note in it.

For a new installation, set the node, port and state directory below.
The upload uses a temporary file in that directory. Only a successful copy
can install the pool, and installation refuses an existing destination.

```bash
(
  set -eu
  node='root@<seller-host>'
  port=22
  state='/opt/dexdo-seller-main/state'
  chmod 600 state/pn_pool.json
  staged=$(ssh -p "$port" "$node" "cd '$state' || exit 1
    if [ -e pn_pool.json ] || [ -L pn_pool.json ]; then
      echo 'Destination pool already exists' >&2
      exit 1
    fi
    mktemp '$state/.pn_pool.XXXXXXXX'")
  trap 'ssh -p "$port" "$node" "rm -f -- \"$staged\""' EXIT
  scp -p -P "$port" state/pn_pool.json "$node:$staged"
  ssh -p "$port" "$node" "test \"\$(stat -c '%u:%a' '$staged')\" = 0:600 &&
    ln -T -- '$staged' '$state/pn_pool.json' &&
    stat -c '%a %U %n' '$state/pn_pool.json'"
)
```

Confirm mode `600` and owner `root`. If a transfer stops or reports an existing
pool, inspect the destination before retrying. For an existing regular pool,
run `./bin/dexdo note list --data-dir state --no-balances` as root from the
deployment directory on the node. Reuse it only if the list contains exactly
the expected note and its ownership and permissions match. For a different
note, unreadable file or symbolic link, stop and check the deployment path and
backups before provisioning. Keep the funding wallet key local; the node needs
only the pool. Then, from the controller, explicitly authorize the
paid market step:

```bash
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass -e seller_gateway_allow_bringup=true
```

The role checks `doctor`, provisions missing offers, then starts the seller.
Provisioning deploys and funds a deal contract and spends the note's funds.
It requires both this flag and fewer existing offer manifests than requested.
Preserve `state/market*.json`, `state/deals/` and recovery files when rerunning;
deleting state is not a way to request a new offer.

Keep `nonce: auto`: the CLI chooses a random 64-bit nonce and checks the derived
address. A fixed or incremented old nonce can reuse an address with incompatible
terms; changing to `auto` does not repair already persisted recovery cursors.

For several offers of the same model and terms, set `seller_gateway_offer_count`
before first provisioning, keep it within `seller_gateway_max_open_deals`,
and fund both balances for the batch. To add offers later, wait for active deals
to finish, cancel resting offers and stop the seller as described under [Operate without losing state](#operate-without-losing-state).
The running seller holds the note's pool lock. Once stopped, increase the count
in the vaulted host file and rerun the playbook with
`-e seller_gateway_allow_bringup=true` to provision the missing offers and
start the seller. Each offer has its own contract and manifest. One seller
process serves them. `seller_gateway_all_or_none: 1` requires a buyer
to take the entire offer. See [multiple offers](seller-03-provision.md#several-offers-at-once).

## Verify the seller from both sides

After a start or restart initiated by the service task, the role waits for a fresh
`seller_ready` log entry. A process manager reporting
`RUNNING` alone does not prove an offer was posted. On the node, inspect status:

```bash
ssh -p '22' 'root@<seller-host>' \
  'cd /opt/dexdo-seller-main && ./server.sh status'
ssh -p '22' 'root@<seller-host>' \
  'cd /opt/dexdo-seller-main && ./server.sh endpoint && ./server.sh fingerprint'
```

Check `book:` for your live sell orders, correct price and volume. `first:` is
the initial posting from the log, not the current book state. Offers expire and
the seller reposts them while operating; use the book reading to check current
availability.

From a different machine, use the endpoint and fingerprint printed above:

```bash
dexdo gateway-check \
  --endpoint 'https://<public-host-or-ip>:10777' \
  --tls-fingerprint '<certificate-sha256-fingerprint>'
```

All six stages should pass in order (`dns_resolve`, `tcp_connect`,
`tls_handshake`, `http2_handshake`, `grpc_challenge`, `challenge_response`).
This check runs without a note, a chain connection or a payment.
Buyers pin the SHA-256 fingerprint of the gateway certificate. Preserve its
state across restarts. If startup fails, read `logs/seller.log` on the node
(`./server.sh logs` follows it) for the cause of a supervisor `spawn error`.

## Operate without losing state

Configuration updates do not automatically restart a running seller.
`policy.json` and other startup settings need a restart to take effect. A
restart drops live buyer connections. When idle, apply an intentional restart
through Ansible:

```bash
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass -e seller_gateway_allow_restart=true
```

The default idle check refuses while connections exist; do not override it
unless you intend to interrupt buyers. To withdraw offers, cancel while the
seller is still alive so it can handle a concurrent match:

```bash
ssh -p '22' 'root@<seller-host>' \
  'cd /opt/dexdo-seller-main && ./server.sh cancel'
```

For a planned stop,
check active deals and let buyers finish, cancel, then stop through the selected
process manager. With supervisord use `./server.sh stop`; with systemd use its
configured unit (`seller_gateway_systemd_unit`) and do not use wrapper
`start`/`stop` commands. Keep the seller's state and backups intact.

Price and volume are fixed in the deployed contract. Editing YAML and restarting
cannot change existing terms. After safely stopping, `./server.sh reprovision
--yes` replaces a single-offer market (`offer_count: 1`), permanently retiring
its unsold offers and partial-fill leftovers while preserving funded deals and
recovery files. If cancellation fails or a buyer wins a concurrent match, keep
the old manifest and restart to serve that buyer before retrying. If replacement
fails after retirement, retry replacement; the old offers stay retired. See
[replacement details](seller-03-provision.md#terms-are-baked-into-the-contract).

For optional automatic replenishment and metrics, read the
[automatic replenishment settings](seller-03-provision.md#automatic-replenishment) and
[seller observability](seller-observability.md) before enabling them.
