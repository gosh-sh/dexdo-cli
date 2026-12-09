# Seller: deploying with ansible

The [seller kit](../../deploy/ansible/README.md) lives in `deploy/ansible/` of
the public `gosh-sh/dexdo-cli` repository and contains `seller.yml`,
`ansible.cfg` and the `base`, `supervisor` and `seller_gateway` roles.
Take the source from your chosen release tag and open `deploy/ansible/` on the controller,
create the private inventory and vault the host variables before running the
playbook. [Configuration walkthrough](seller-guide.md#configure-ansible)

Run the first installation from the directory containing `seller.yml`. It
creates the directories where the operator will later place the seller pool.

```bash
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass
```

## The inventory

Use the supplied YAML sample, `inventory.example.yml`. Preserve the types of
host variables, for example `supervisor_install: false` as a YAML boolean.

Two groups:

| group | who is in it | what for |
|---|---|---|
| `gateway` | every seller | gets the `seller_gateway` role |
| `gateway_extra` | a second or later seller on an already prepared machine | excluded from host preparation |

The inventory knows nothing about the model: that is deployed separately, by its
own route. The machine is usually the same one anyway -- the seller reaches the
model over `127.0.0.1`, so the provider key never leaves the node.

`gateway_extra` exists because a second seller is the same physical machine
under a second name. The packages are already on it and there is nothing to
prepare twice, so the first play runs over `all:!gateway_extra` and the second
over the whole of `gateway`:

```yaml
- name: Prepare the hosts
  hosts: all:!gateway_extra
  roles: [base, supervisor]

- name: Seller gateways
  hosts: gateway
  roles: [seller_gateway]
```

## Variables

The defaults are in `roles/seller_gateway/defaults/main.yml`, which also
explains why each one is what it is. They are overridden in
`host_vars/<host>.yml`.

Three are mandatory, and their absence is caught by the role's very first task:

- `seller_gateway_served_model` -- how the model names itself in `/v1/models`;
- `seller_gateway_frame_model` -- the name **on chain**, which must match the
  market byte for byte: it is hashed into the order book's address. It does not
  have to match how the model names itself in `/v1/models` -- the registry may
  well carry the name without the quantization suffix. One extra space
  addresses a different book, and the client rejects such a name rather than
  cleaning it up;
- `seller_gateway_upstream_api_key` -- the key to the model itself. Set it with `ansible-vault edit`
  in the encrypted host file.

One more is worth setting straight away even though it is not treated as
mandatory: `seller_gateway_nonce: auto`. That is the default too; there is no
reason to change it to a number, and why is explained under
[provisioning](seller-03-provision.md#the-nonce).

The presence of `python3 sed awk grep ss openssl curl` is checked as well. That
check comes first, before a single file reaches the node: the same thing used to
be done by `check_tools`, but only at install time.

## Deployment order

`tasks/main.yml` only lists them; all the work is in separate files. The order
does not get rearranged -- each step builds on the previous one.

| file | what it does |
|---|---|
| `assert.yml` | the mandatory variables and the utilities on the host |
| `release.yml` | in release mode, download and verify the archive and locate the network manifest on the controller |
| `config.yml` | directories, `.env`, `policy.json`, `models.json`, the provider key |
| `client.yml` | the `dexdo` binary from a release, the network manifest, `server.sh` |
| `manager.yml` | which process manager owns the seller, and its unit |
| `market.yml` | the market -- **the only step that can spend SHELL** |
| `service.yml` | start; restart only when explicitly asked |

`config.yml` comes before `client.yml` because it owns the directory tree, and
`client.yml` writes inside it.

### The binary comes from a release

`release.yml` downloads the tarball from
`github.com/gosh-sh/dexdo-cli/releases`, verifies it against the `SHA256SUMS`
from the same release and extracts the binary. The archive is chosen for the
**node's** architecture, not the controller's. The node needs no repository
checkout, and neither machine needs a Rust toolchain; the controller only needs
the Ansible kit from the public repository source. In the vaulted host file,
set `seller_gateway_dexdo_version` to the release tag of that kit. Before
upgrading a release inventory that omitted the version, add this setting or
explicitly choose `latest` to retain the old rolling behavior.
[Inventory migration](../../deploy/ansible/README.md#upgrading-an-existing-release-inventory)

What is downloaded goes into a cache on the controller,
`~/.cache/dexdo-releases/<version>/`, so a repeat run does not pull the same archive again.

The build is the same for every network, with no feature flags; the network is
chosen solely by `DEXDO_MANIFEST`. The tarball carries **only**
`mainnet.manifest.json`. These are public contract addresses, so no private
checkout is needed for them. For another network, set
`seller_gateway_manifest_file` to its manifest on the controller.

For a local binary, set `seller_gateway_cli_source: local` and provide
absolute paths on the controller for `seller_gateway_dexdo_bin` and
`seller_gateway_manifest_file`. The binary must match the node's OS and
architecture and the manifest must match `seller_gateway_network`.

### The process manager

`seller_gateway_process_manager: auto` decides by what is already on the
machine:

- **supervisord** -- GPU nodes usually arrive with it;
- **systemd** -- an ordinary host; survives a reboot and brings the seller back
  after a crash;
- **none** -- `setsid`+`nohup` from `server.sh` itself. It works, but after a
  crash or a reboot nobody brings the seller back, and a dead gateway on a live
  deal means a buyer falling through to their own `dead_gateway` policy. Fine
  for a trial, not for money.

The first play installs supervisord when `supervisor_install: true`. To
choose systemd explicitly, set `supervisor_install: false` and
`seller_gateway_process_manager: systemd`. The systemd unit calls
`server.sh cancel` through `ExecStop`; under supervisord, `service.yml`
calls the same command before a restart.

### A restart is not a side effect

A restart drops every live gRPC connection; a buyer mid-stream sees a dead
gateway and acts on their own policy (`retry_then_reclaim`). So a configuration
change **does not by itself restart the seller**: the role renders the files and
tells you that the running process is on the old ones.

`policy.json` is read once at startup -- no SIGHUP, no file watching.

```
# the run where a restart is genuinely wanted
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass -e seller_gateway_allow_restart=true
```

Even then the role refuses if something is connected to the gateway's port right
now. That check is lifted with
`-e seller_gateway_restart_requires_idle=false`, which is precisely the
statement "I agree to cut a buyer off mid-sentence".

When the service task starts or restarts the managed seller, it waits for a
fresh `seller_ready` entry in the log. Verify the live book and gateway after
every installation. [Seller verification](seller-guide.md#verify-the-seller-from-both-sides)

## Note custody and market changes

Create the note where you keep the funding wallet key. The role tightens the
mode of an existing pool to 0600. After the first installation, verify the
address in the single-note pool and copy it manually. Use the
[transfer and authorization steps](seller-guide.md#install-copy-the-pool-then-authorize-provisioning).

The paid market step runs only with explicit authorization and missing offers.
Use `server.sh reprovision --yes` only after a planned stop when replacing
the single-offer market with new terms. [Replacing offers](seller-03-provision.md#terms-are-baked-into-the-contract)

---

Next: [provisioning and startup](seller-03-provision.md).
