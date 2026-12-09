# Seller: prerequisites

What has to exist before the first `ansible-playbook` run. The client, the note
and the pool are all made **on your own machine**; only the pool travels to the
node.

For the ordered installation and paid deployment commands, follow the
[seller guide](seller-guide.md#budget-and-deploy-the-seller-note). This page
explains the installation choices, balances and files used by those commands.

## The client

One binary from a release is all that is needed. No `dexdo-cli` checkout and no
Rust toolchain anywhere, neither here nor on the node: nothing is built, a
prebuilt binary is used.

The easiest way is the release's own installer:

```
curl -fsSL https://github.com/gosh-sh/dexdo-cli/releases/latest/download/install.sh | sh
```

It does three things: puts the binary in `~/.local/bin`, puts the mainnet
manifest in `~/.dexdo/manifest.json`, and appends `~/.local/bin` to PATH in the
shell config. The last one is switched off with `DEXDO_NO_MODIFY_PATH=1`, and
then PATH is yours to edit.

Right after installing it is worth calling

```
dexdo doctor
```

This is a read and spends nothing: it prints the chain version and the contract
pins, which answers the one question that matters at this point -- whether the
client sees the network at all.

### The manifest picks the network

Without a manifest the client does not work at all, and says so plainly:
"nothing says which network this client talks to, and nothing is assumed in its
place". The file names its own network in the `network` field, so choosing the
file is choosing the network.

The only default path is `~/.dexdo/manifest.json`, and the client looks
**nowhere else**: not in the current directory, not next to the binary, not in
`~/.config`. For mainnet that is enough -- `install.sh` put the file there. Any
other network has to be named explicitly:

```
export DEXDO_MANIFEST='/absolute/path/to/network.manifest.json'
```

The release carries the mainnet manifest. For another network, supply its
manifest to the local CLI through `DEXDO_MANIFEST` and to the Ansible controller
through `seller_gateway_manifest_file`.

### When a specific version is needed

`install.sh` always installs the latest release; it has no flag for picking a
tag. When you need the same build that runs on the node
(`seller_gateway_dexdo_version`), take the tarball from the release directly:

```
https://github.com/gosh-sh/dexdo-cli/releases/download/v<version>/dexdo-<version>-x86_64-linux.tar.gz
```

It is built for linux and macos, on x86_64 and aarch64. `SHA256SUMS` sits next
to it, and the checksum is worth verifying -- that is exactly what the file is
for.

The role takes the same route and never calls `install.sh`. It downloads the
tarball to the machine the run starts from, verifies the checksum, unpacks it
into a cache (`~/.cache/dexdo-releases`) and copies the binary from there into
`bin/dexdo` on the node. The archive is chosen for the **node's** architecture,
not the controller's. Pin the node's CLI to the same tag as its Ansible kit.

## The working directory

The client needs somewhere to keep the files it creates and reads back later;
that place is given by `--data-dir`. What is passed is a `state` subdirectory
inside the working directory -- hence `--data-dir state` in the seller guide.

The main thing that appears there is `state/pn_pool.json`. That file *is* the
notes you created, which makes it keys to money; its mode must be 0600. Next to
it, under `state/wallet/`, the client keeps the wallet binding -- the next
section.

Keep one working directory per seller and network, for example
`~/dexdo/mainnet/infer-1/`. Deploy appends to an existing pool. An initial
provision selects the first note in that pool. Use a new seller's dedicated
pool and verify its one note before copying it.

## The wallet binding

The wallet is where the money for a note comes from. The client can remember it
on its own: a binding is made once per network and lives in the working
directory, under `state/wallet/`:

```
active/<network>.json       which binding is currently active
bindings/<id>/hot.key       the key, mode 0600
bindings/<id>/onboarding.json
```

`active/<network>.json` holds the hot and vault addresses and the path to the
key file. Each network has its own binding, which is why they are split by
network.

A binding is made through the Acki Nacki wallet: the client sends a request to
the profile, the confirmation arrives in the app, and after that the record
moves to `complete`. For the commands, see `dexdo wallet --help`.

A binding is not mandatory. One thing matters: the client has to work out which
wallet to spend from. There are two ways to tell it, and either works.

**With flags, per command** -- `--multisig-address` and
`--multisig-private-key`. This is the main route in these docs: the wallet is
named right in the command that spends the money. A flag applies to its own run
only and creates no binding.

**With a binding, once** -- then both flags are simply omitted and the client
uses the active binding for the network it is working in. Convenient when there
is one wallet and many commands.

The explicit flags take precedence for that command. Use a supported
`UpdateCustodianMultisigWallet_v2` Hot wallet with one required confirmation.
See [Wallets and funds](../wallets-and-funds.md) for supported onboarding paths.

## How much the note must hold

A note is the wallet that deals are paid from. To sell, it has to hold money for
bonds. Here is how much.

### A bond is taken for every open deal

Opening a deal, the seller posts a bond -- **two tick prices**. A tick is a
million billable tokens. Billing counts non-cached input plus output, subject
to the deal's billing limits. At 40 SHELL per tick the bond is 80 SHELL.

The bond mirrors the buyer's: both sides post the same amount, and exactly as
much as can be disputed on the deal. That is why it does not depend on the size
of the offer: whether you post 10 ticks or 450, one deal still costs two tick
prices.

Note that the count is over **simultaneously open** deals, not over a day's
worth. A deal closes, its bond comes back and is available again.

### A note has two separate pockets

They are easy to confuse, and the consequences differ.

| pocket | where it comes from | what it pays for |
|---|---|---|
| trading balance | the nominal paid when the note was created | **deal bonds** |
| gas pocket | the 250 SHELL a note receives at birth | deploying deal contracts, transaction gas |

Bonds are paid **out of the trading balance only**. A full gas pocket will not
help you trade, and the other way round.

### The formula

```
needed = sum over all models (2 x tick_price x max_simultaneous_deals) x 1.1
```

The ten percent is headroom, just in case.

The result then has to be **rounded up**, because note nominals are fixed
banknotes rather than arbitrary amounts:

```
100   1 000   10 000   100 000   1 000 000 SHELL
```

Nothing in between exists. The step between banknotes is almost always larger
than the ten percent, so in practice the rounding decides the outcome, not the
multiplier.

### Example

40 SHELL per tick, a limit of 225 simultaneous deals:

```
2 x 40 x 225  = 18 000 SHELL
with headroom = 19 800 SHELL
banknote      -> 100 000 SHELL
```

The note may well be smaller than that. With a balance of 880 SHELL you get
about ten simultaneous deals rather than 225, and that is fine as long as the
gap is deliberate: a high limit is often set on the reasoning that the requests
may not come anyway, so the limit is not in the way.

When the money runs out, the next deal is rejected, and the rejection blocks the
next residual deployment -- the seller stops, but nothing is wasted and nothing
is lost. A limit in the settings is a claim, not a funded capability.

### The gas pocket, separately

At a note's birth it is **always 250 SHELL**, whatever nominal was chosen. It
pays for contract deployments and deal gas. Check the current balance when planning additional offers.

When it runs out, top it up with `dexdo note topup`. That is a gas top-up and it
is quick. There is no need to create a new note for it: deploying one computes a
cryptographic proof and takes minutes.

## Deploying a note: the details

The command runs on the machine that holds the wallet key: the key is what
grants the right to spend, and without it there is nothing to create a note
with. The seller's node does not need the key -- the pool that comes out at the
end is enough for it.

Fund the Hot with the nominal plus 250 SHELL in ECC[2] and a separate native
balance of at least 0.507002 vmshell. For example, N1000 needs 1,250 SHELL in
ECC[2]. The native minimum is the wallet funding check.

With a funded Hot wallet, explicit wallet address, key and nominal, starting
the command authorizes payment. Run the deploy example **once** for a new seller.
An active wallet binding in the same data directory can supply the address and
key. The `--non-interactive` option makes missing input an error.

Creating a note takes minutes -- the client computes a cryptographic proof -- and
its submitted payment cannot be cancelled. If it was interrupted after payment,
keep the recovery file and run the [recovery command](seller-guide.md#budget-and-deploy-the-seller-note). Recovery resumes that paid deploy, automatically
reproves when safe, and records the note without another wallet payment. Use the
original network's manifest. If no payment was submitted, recovery refuses; rerun
the original `note deploy` command unchanged. Recovery still needs the original
event's historical data.

### The pool is the key to the money

What comes out is `state/pn_pool.json`. It holds the note's secret key, and
that is the only key: there is no tree it can be derived from again. Lose the
file and the note goes with it, along with everything in it -- there is nothing
else to take the money out with.

Hence the rules: mode 0600, never in git, and a backup made by hand, kept
with the funding wallet backup. Before transfer, run `dexdo note list --data-dir
state --no-balances` in the seller working directory. Confirm a single note whose
full address matches the successful deployment or recovery.

Ansible neither creates, reads nor copies this file. The only thing the role
does with it is keep the mode at 0600 if the file is already in place.

## The directory on the node

The role creates it, together with `bin/ logs/ manifest/ state/ secrets/`;
`state` and `secrets` are 0700. Nothing to do by hand.

One decision is required -- the **path**, in the vaulted `host_vars/<host>.yml` beside the inventory. It
has to differ for every seller on a machine:

```
/opt/dexdo-seller-main        the first seller
/opt/dexdo-seller-second      a second one on the same machine
```

A shared path means a shared `state/`: one pool, one `market.json` and one match
cursor across both. Along with the path, the supervisord program name
(`seller_gateway_supervisor_program`) and the port (`seller_gateway_listen`)
have to be kept apart as well.

### The process manager

A process manager has to own the seller: otherwise nobody brings it back after a
crash or a reboot, and a dead gateway on a live deal is a buyer arriving
nowhere.

supervisord is the simplest choice, and it is usually on the node already. If it
is absent, the playbook installs the package (`supervisor_install: true`, the
default), but it **will not touch one that is already running**: other processes
may hang under it, and a restart would kill them all. For systemd, set
`supervisor_install: false` and `seller_gateway_process_manager: systemd` on the host. With
neither, `server.sh` starts the seller under its own `setsid`+`nohup` -- fine for
a trial, not for money.

And if supervisord is on the node, it must have a config directory
(`/etc/supervisor/conf.d` or equivalent): otherwise the role stops and asks for
it to be named explicitly.

---

Next: [deploying with ansible](seller-02-ansible.md).
