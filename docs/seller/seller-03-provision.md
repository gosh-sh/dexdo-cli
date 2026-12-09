# Seller: provisioning and startup

Provisioning spends funds from the seller note to deploy and fund a
`TokenContract`. Perform these steps after configuring the node, model
endpoint and market terms. [Configure Ansible](seller-guide.md#configure-ansible)

## The order of things

1. Run the first playbook installation from the controller. It prepares the
   deployment directory on the node.
2. On the local machine holding the pool, use `dexdo note list --data-dir state
   --no-balances` to confirm exactly one note with the expected address. Install
   the pool at an unused path with mode 0600 and check the owner on the node.
   If a pool already exists, verify its note address before reusing it. [Transfer commands](seller-guide.md#install-copy-the-pool-then-authorize-provisioning)
3. From the controller's kit directory, authorize the paid step for that node.

```bash
ansible-playbook -i "$HOME/.config/dexdo-seller/inventory.yml" seller.yml \
  --limit infer-1 --ask-vault-pass -e seller_gateway_allow_bringup=true
```

For `provision` to fire, **both** conditions have to hold:

- `seller_gateway_allow_bringup=true` -- a decision for this particular run;
- fewer offers exist than `seller_gateway_offer_count` asks for -- there is
  something left to create.

So an ordinary run cannot provision, and a run with the flag cannot provision an
offer twice. `server.sh provision` carries the same check itself: it counts the
manifests and creates only the missing ones.

### Several offers at once

One seller can hold several offers of the same model and terms, each a deal
contract of its own, and serve them all from one start. Set this before first
provisioning. To increase the count on a running seller, wait for active deals
to finish, cancel resting offers, and stop the seller to release its pool lock.
Then update the vaulted host file and run the authorized playbook again.

```yaml
seller_gateway_offer_count: 50
seller_gateway_max_ticks: 50
seller_gateway_all_or_none: 1
seller_gateway_nonce: auto
seller_gateway_max_open_deals: 50
```

`server.sh provision` runs `dexdo provision` once per missing offer. The first
offer is `state/market.json`, the one the seller is started with; the others are
`state/market-2.json` ... `state/market-50.json`. Each provision also records its
deal in `state/deals`, and the seller loads every deal of its note from there
when it starts, so it is started once, the same way as with one offer.

For a batch, the wrapper passes `--require-funds-for` while more than one
offer remains, counting the current offer. The client then refuses before deploying anything
unless the note covers all of them: the deploy deposits out of the note's gas
pocket and the `2P` seller bonds out of its trading balance, each counted on its
own. A note that is short stops the run before the first contract, and the
refusal says how much is missing. A run that stopped halfway for any other
reason resumes at the first missing offer.

`seller_gateway_all_or_none: 1` makes every offer buyable only whole: one buyer
takes all `seller_gateway_max_ticks`, or the offer keeps resting. The choice is
written into each offer's manifest (`"all_or_none": true`), and the seller reads
it from there; there is no seller flag for it.

The role refuses before anything is copied when `seller_gateway_offer_count` is
above `seller_gateway_max_open_deals`, or above 1 without
`seller_gateway_nonce: auto`: either would deploy some offers and then refuse the
rest, with the deployed ones already paid for.

Before spending, the role runs `server.sh doctor` and goes no further if it
failed. On success it re-reads `market.json` and renders the supervisord config
again: `autostart` in it depends on whether a market exists.

## The nonce

In `host_vars/<host>.yml`, before provisioning:

```yaml
seller_gateway_nonce: auto
```

After that the nonce needs no further thought. The rest of this section is about
why, and about what to do if you inherited a different one.

### Why auto and not a number

The nonce determines the **address** of a deal's contract: the address is
derived from the pair "seller's public key plus nonce". The key is always the
same one, so the nonce is the only thing that puts deals at different addresses.
`auto` takes a random 64-bit value and checks that the address is free; that is
the mode the client itself recommends.

An explicit nonce is useful for reproducible provisioning. Reusing one
can refer to a contract with earlier terms, and incompatible terms prevent
startup. An address with immutable transaction history may also be unavailable.
Use `auto` for a new market. Preserve existing recovery cursors in
`state/deals/seller-watch/` when troubleshooting an earlier deployment.

### Terms are baked into the contract

`price_per_tick` and `max_ticks` are fixed at construction time. Changing them
in `host_vars` and running the playbook does not change them on chain: `.env` is
updated, the chain is not, and the seller comes up with the same mismatch.
Different terms mean a new contract, that is, `reprovision`.

For a single-offer market (`seller_gateway_offer_count: 1`), stop the seller before running `./server.sh reprovision --yes`. It cancels and permanently retires
the previous model's unsold offers, including partial-fill leftovers, while keeping already funded
deals and their recovery files. A cancellation failure or concurrent match keeps the previous
`state/market.json` available; restart the seller to service a winning buyer before retrying.
The CLI equivalent is `dexdo provision --replace-market <previous market.json>` with the same
seller note and deals directory. Start the seller with the replacement manifest when it succeeds.
If the new provision fails after retirement, retry the replacement; the retired offers stay retired.

## Checking

```
ssh -p '22' 'root@<seller-host>' 'cd /opt/dexdo-seller-main && ./server.sh status'
```

The line to look at is `book:` -- it reads the book directly, through
`dexdo orders list`:

```
book:    1 live, 25 expired - own rows, read from the book
  * order_id=138 side=sell tc=f23f4bc7.. price_per_tick=40 ticks=446 deadline_utc=2026-10-01T07:53:24Z expired=no
```

From outside, with no note and no chain:

```
ssh -p '22' 'root@<seller-host>' 'cd /opt/dexdo-seller-main && ./server.sh endpoint && ./server.sh fingerprint'
dexdo gateway-check --endpoint 'https://<public-host-or-ip>:10777' \
  --tls-fingerprint '<certificate-sha256-fingerprint>'
```

The six stages are `dns_resolve`, `tcp_connect`, `tls_handshake`, `http2_handshake`,
`grpc_challenge`, `challenge_response`. The endpoint must be `https://`. The
fingerprint is a SHA-256 over the certificate's DER, and the buyer pins exactly
that -- there is no PKI involved at all; the certificate survives restarts, so
the fingerprint does not change.

## What happens on its own after that

Resting sell orders have a deadline. While the seller is operating it can
repost an expired offer. The `first:` line in `server.sh status` shows initial
posting information from the log. Use the `book:` line for current availability.

## Automatic replenishment

To authorize a new paid provision after a fully consumed AON deal settles
normally, set these host variables before provisioning the initial market.

```yaml
seller_gateway_auto_replenish: 1
seller_gateway_offer_count: 1
seller_gateway_all_or_none: 1
seller_gateway_subscription: 0
seller_gateway_nonce: auto
```

Set `seller_gateway_max_ticks` to at least 2 and fund the note for subsequent
offers. The wrapper checks the settlement receipt before spending and keeps
its state in `state/auto-replenish/`. Preserve that directory, the deal records
and the recovery files. Review replenishment decisions in `logs/replenish.log`.

## Withdrawing the offer

```
ssh -p '22' 'root@<seller-host>' 'cd /opt/dexdo-seller-main && ./server.sh cancel'
```

Cancel while the seller is alive so it can handle a concurrent match. Wait for
active buyers to finish and verify the book before a planned stop. The role
calls `cancel` before a supervisord restart. Under systemd, `ExecStop` calls it.
