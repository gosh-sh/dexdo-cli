#!/usr/bin/env python3
"""Optional sequential AON lifecycle, entered only through server.sh run."""

import fcntl
import json
import os
from pathlib import Path
import re
import secrets
import signal
import subprocess
import sys
import tempfile
import time

# getDeal and settlement-receipt report raw nanoSHELL; provision/market.json
# express their price in whole SHELL (1 SHELL = 1e9 raw).
SHELL_RAW = 1_000_000_000


class Refusal(Exception):
    pass


class NotStarted(Refusal):
    """The child definitely never started; no financial message was sent."""


def address(value, tc=False):
    if not isinstance(value, str):
        raise Refusal("missing address")
    if re.fullmatch(r"0:[0-9a-fA-F]{64}", value):
        # The CLI's receipt still writes legacy getter addresses. Its shared
        # parser assigns legacy notes to system DApp 4; explicit DApps are kept.
        dapp = value[2:] if tc else "0" * 63 + "4"
        value = dapp + "::" + value[2:]
    if not re.fullmatch(r"[0-9a-fA-F]{64}::[0-9a-fA-F]{64}", value):
        raise Refusal("unsupported address format")
    return value.lower()


def number(value):
    if isinstance(value, bool) or not re.fullmatch(r"[0-9]+", str(value)):
        raise Refusal("expected unsigned decimal integer")
    return int(value)


def read(path):
    with path.open() as source:
        return json.load(source)


def save(path, value):
    """A spending identity must survive both process interruption and reboot."""
    temporary = path.with_name(path.name + ".tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w") as output:
        json.dump(value, output, sort_keys=True)
        output.write("\n")
        output.flush()
        os.fsync(output.fileno())
    os.replace(temporary, path)
    descriptor = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


class Replenisher:
    def __init__(self, root, seller_args):
        self.root = Path(root)
        self.state = self.root / "state"
        self.directory = self.state / "auto-replenish"
        self.market_path = self.state / "market.json"
        self.journal_path = self.directory / "journal.json"
        self.handoff = self.directory / f"seller-{os.getpid()}.json"
        self.binary = self.root / "bin/dexdo"
        self.seller_args = seller_args
        self.seller = None
        self.child = None
        self.stopping = False
        self.log = None

    def event(self, name, **fields):
        print(json.dumps({"time_unix": int(time.time()), "event": name, **fields}),
              file=self.log, flush=True)

    def stop(self, signum, _frame):
        self.stopping = True
        for child in (self.child, self.seller):
            if child is not None and child.poll() is None:
                child.send_signal(signum)

    def start_seller(self, market, hold=False):
        if self.stopping:
            raise NotStarted("operator shutdown; seller not started")
        self.handoff.unlink(missing_ok=True)
        self.event("seller_start", token_contract=market["token_contract"])
        self.seller = subprocess.Popen(
            [str(self.binary), *self.seller_args], stdin=subprocess.DEVNULL,
            env={**os.environ, "DEXDO_SELLER_REPLENISH_HANDOFF": str(self.handoff),
                 "DEXDO_SELLER_REPLENISH_HELD_TC": market["token_contract"] if hold else ""},
        )
        if self.stopping:
            self.seller.send_signal(signal.SIGINT)

    def has_other_seller_deal(self, market):
        selected = address(market["token_contract"], tc=True)
        for path in (self.state / "deals").glob("deal-*-seller.json"):
            record = read(path)
            if (record.get("role") == "seller" and record.get("network") == market["network"]
                    and address(record["token_contract"], tc=True) != selected):
                return True
        return False

    def wait_for_market(self, market):
        tc = market["token_contract"]
        if self.seller is None:
            self.start_seller(market)
        while not self.stopping:
            result = self.seller.poll()
            if result is not None:
                self.seller = None
                self.event("seller_exit", token_contract=tc)
                if result:
                    raise Refusal(f"CLI operation seller exited {result}; recovery state kept")
                return False
            try:
                handoff = read(self.handoff)
            except FileNotFoundError:
                handoff = {}
            if handoff.get("phase") == "failed":
                raise Refusal("seller could not safely continue the replenishment note")
            if (handoff.get("phase") == "idle"
                    and address(handoff.get("token_contract"), tc=True) == address(tc, tc=True)):
                return True
            time.sleep(0.1)
        raise Refusal("operator shutdown; no next operation submitted")

    def activate_market(self, market):
        if not self.stopping:
            save(self.handoff, {"phase": "activate", "token_contract": market["token_contract"]})

    def finish_seller(self):
        # The other notes keep serving after a replenishment refusal. Only stop watching the
        # handoff; the wrapper still owns and forwards operator signals to the existing seller.
        self.handoff.unlink(missing_ok=True)
        if self.seller is not None:
            while self.seller.poll() is None:
                try:
                    self.seller.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    # A lane finishing concurrently with the refusal may just have written idle.
                    self.handoff.unlink(missing_ok=True)
            self.seller = None
        self.handoff.unlink(missing_ok=True)

    def call(self, arguments, capture=False):
        if self.stopping:
            raise NotStarted("operator shutdown; no next operation submitted")
        # Popen closes the wrapper flock in every child (Python descriptors are
        # close-on-exec). A dead wrapper cannot leave an inherited lock behind.
        try:
            self.child = subprocess.Popen(
                [str(self.binary), *arguments], stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE if capture else None,
                stderr=self.log if capture else None,
            )
        except OSError as error:
            raise NotStarted(f"CLI child could not start: {error}") from error
        if self.stopping:
            self.child.send_signal(signal.SIGINT)
        output, _ = self.child.communicate()
        result = self.child.returncode
        self.child = None
        if self.stopping:
            raise Refusal("operator shutdown; no next operation submitted")
        if result:
            if capture and output:
                self.log.write(output.decode("utf-8", errors="replace"))
                self.log.flush()
            raise Refusal(f"CLI operation {arguments[0]} exited {result}; recovery state kept")
        return output

    def receipt(self, market):
        payload = self.call([
            "settlement-receipt", market["token_contract"], "--json",
            "--data-dir", str(self.state), "--non-interactive",
        ], capture=True)
        receipt = json.loads(payload)
        if (receipt.get("schema") != "dexdo.settlement-receipt.v1"
                or receipt.get("proof_level") != "chain_event_observed"
                or receipt.get("network", {}).get("name") != market["network"]
                or address(receipt.get("token_contract", {}).get("address"), tc=True)
                != address(market["token_contract"], tc=True)):
            raise Refusal("receipt identity does not match the saved market")
        seller = receipt.get("parties", {}).get("seller_note", {}).get("address")
        if seller is not None and address(seller) != address(market["seller_note"]):
            raise Refusal("receipt seller note does not match the saved market")
        issues = receipt.get("consistency_issues")
        # Destroyed TCs have no live seller getter. The CLI cannot cross-check
        # both note credits in that case. Never ignore other inconsistencies.
        if not isinstance(issues, list) or set(issues) - {"deal_money_conservation_unverified"}:
            raise Refusal("receipt has unresolved consistency issues")
        return receipt

    def snapshot(self, market, receipt):
        terms = receipt.get("deal", {}).get("terms")
        if (receipt.get("token_contract", {}).get("account_status") != "active"
                or receipt.get("token_contract", {}).get("code_identity", {}).get("matches_manifest") is not True
                or not isinstance(terms, dict)):
            raise Refusal("no cached live deal terms; cannot infer full use from a closed TC")
        if (number(terms["max_ticks"]) != number(market["max_ticks"])
                or number(terms["price_per_tick"]) != number(market["price_per_tick"]) * SHELL_RAW
                or number(terms["tick_size"]) == 0):
            raise Refusal("live deal terms do not match the market")
        seller = receipt.get("parties", {}).get("seller_note", {}).get("address")
        if seller is None or address(seller) != address(market["seller_note"]):
            raise Refusal("live seller identity is unavailable")
        return number(terms["tick_size"])

    def completed(self, market, tick_size, receipt):
        terminal = receipt.get("terminal", {})
        if (terminal.get("status") != "terminal" or terminal.get("kind") != "StreamStopped"
                or not terminal.get("message_id")
                or receipt.get("token_contract", {}).get("account_status") != "inactive"):
            return False
        events = receipt.get("settlement_sequence", [])
        if not isinstance(events, list):
            raise Refusal("invalid settlement sequence")
        if any(event.get("kind") in {
            "ProbeBurned", "StreamDisputed", "DisputeResolved", "StreamReclaimed"
        } for event in events):
            return False
        stops = [event for event in events if event.get("kind") == "StreamStopped"]
        if (len(stops) != 1 or stops[0].get("message_id") != terminal["message_id"]
                or stops[0].get("payload") != terminal.get("payload")):
            raise Refusal("terminal event is not present in the settlement sequence")
        cap = number(market["max_ticks"]) * tick_size
        claims = [number(event["payload"]["claimed"]) for event in events
                  if event.get("kind") == "TicksClaimed"]
        # Claimed is cumulative tokens, never a sum of claim events or chunks.
        return bool(claims) and max(claims) == cap

    def trading_balance(self, note, source=False):
        document = json.loads(self.call([
            "note", "balance", "--note-addr", note, "--json",
            "--data-dir", str(self.state), "--non-interactive",
        ], capture=True))
        if (document.get("schema") != "dexdo.note_balance.v1"
                or address(document.get("note")) != note or document.get("status") != "Active"
                or document.get("balance", {}).get("read") is not True
                or document.get("busy", {}).get("read") is not True
                or document.get("busy", {}).get("busy") is not False):
            raise Refusal("profit transfer needs a readable, active, idle note trading balance")
        gate = document.get("withdraw_gate", {})
        if source and (gate.get("read") is not True or "held_by" not in gate or gate["held_by"] is not None):
            raise Refusal("seller note is held or its transfer gates are unreadable")
        currencies = document["balance"]["currencies"]
        if not isinstance(currencies, list):
            raise Refusal("invalid note trading currencies")
        balances = {}
        for entry in currencies:
            currency = number(entry["currency"])
            if currency in balances:
                raise Refusal("duplicate note trading currency")
            balances[currency] = number(entry["raw"])
        # A successfully read map without currency 2 proves a zero SHELL record.
        return balances.get(2, 0)

    def stable_balances(self, source, destination):
        first = (self.trading_balance(source, source=True), self.trading_balance(destination))
        second = (self.trading_balance(source, source=True), self.trading_balance(destination))
        if first != second:
            raise Refusal("profit transfer balance reads disagree; no new transfer submitted")
        return first

    def sender_key(self, source):
        # Do not let malformed pool contents or a secret value enter diagnostics.
        try:
            pool_path = self.state / "pn_pool.json"
            if not pool_path.is_file() or pool_path.stat().st_mode & 0o077:
                raise ValueError()
            matches = []
            for entry in read(pool_path)["notes"]:
                try:
                    matches_source = address(entry.get("address")) == source
                except Refusal:
                    continue
                if matches_source:
                    matches.append(entry)
            if len(matches) != 1:
                raise ValueError()
            secret = matches[0]["owner_secret_key_hex"]
            if not isinstance(secret, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", secret):
                raise ValueError()
            return secret
        except (OSError, ValueError, KeyError, TypeError, AttributeError):
            raise Refusal("cannot resolve the sender owner key from its pool entry") from None

    def collect_profit(self, journal, receipt=None):
        source = journal["context"]["seller_note"]
        destination = journal["context"]["profit_note_addr"]
        if journal["phase"] != "collecting":
            bonds = [number(event["payload"]["amount"]) for event in receipt["settlement_sequence"]
                     if event.get("kind") == "SellerBondFunded"]
            if len(bonds) != 1 or bonds[0] <= 0:
                raise Refusal("profit reserve needs one positive SellerBondFunded receipt")
            source_before, destination_before = self.stable_balances(source, destination)
            if source_before < bonds[0]:
                raise Refusal("seller trading balance is below its next-offer bond reserve")
            surplus = source_before - bonds[0]
            journal.update(phase="collecting", profit={
                "source": source, "destination": destination, "reserve": bonds[0],
                "source_before": source_before, "destination_before": destination_before,
                "surplus": surplus, "target": destination_before + surplus, "attempted": False,
            })
            save(self.journal_path, journal)
        plan = journal["profit"]
        if (plan["source"] != source or plan["destination"] != destination
                or number(plan["reserve"]) <= 0
                or number(plan["source_before"]) - number(plan["reserve"]) != number(plan["surplus"])
                or number(plan["destination_before"]) + number(plan["surplus"]) != number(plan["target"])):
            raise Refusal("profit plan identity or amounts are inconsistent; keep recovery state")
        current_source, current_destination = self.stable_balances(source, destination)
        if current_source < plan["reserve"]:
            raise Refusal("seller reserve is not preserved; no transfer or provision submitted")
        reached = current_destination >= plan["target"]
        if reached and current_source != plan["reserve"]:
            raise Refusal("destination target reached without the planned source debit; transfer outcome unresolved")
        if not reached and plan["attempted"]:
            raise Refusal("profit transfer outcome unresolved; inspect both notes and keep its plan; automatic resend refused")
        if not reached:
            if (current_source, current_destination) != (plan["source_before"], plan["destination_before"]):
                raise Refusal("profit balances changed before transfer launch; inspect its frozen plan")
            secret = self.sender_key(source)
            key_path = None
            try:
                with tempfile.NamedTemporaryFile(mode="w", dir=self.directory, prefix="profit-key-", delete=False) as key:
                    key_path = Path(key.name)
                    key.write(secret)
                del secret
                attempted_before_launch = plan["attempted"]
                plan["attempted"] = True
                save(self.journal_path, journal)
                whole, fraction = divmod(plan["target"], SHELL_RAW)
                target = f"{whole}.{fraction:09d}"
                self.event("profit_transfer_start", source=source, destination=destination,
                           surplus_raw=plan["surplus"], reserve_raw=plan["reserve"], target_raw=plan["target"])
                try:
                    if read(self.market_path) != journal["market"]:
                        raise NotStarted("market changed before profit transfer launch")
                    self.call([
                        "note", "transfer", "--note-addr", source, "--note-key", str(key_path),
                        "--to-note-addr", destination, "--to", target,
                        "--data-dir", str(self.state), "--non-interactive",
                    ], capture=True)
                except NotStarted:
                    plan["attempted"] = attempted_before_launch
                    save(self.journal_path, journal)
                    raise
            finally:
                if key_path is not None:
                    key_path.unlink(missing_ok=True)
            current_source, current_destination = self.stable_balances(source, destination)
            if current_source != plan["reserve"] or current_destination < plan["target"]:
                raise Refusal("profit transfer is not confirmed by both notes; keep plan, never resend automatically")
        journal["phase"] = "collected"
        save(self.journal_path, journal)
        self.event("profit_collection_confirmed", destination=destination,
                   target_raw=plan["target"], source_balance_raw=current_source, reserve_raw=plan["reserve"])
        return journal

    def validate_market(self, market, context, nonce=None):
        for field in ("network", "frame_model", "price_per_tick", "max_ticks"):
            if str(market.get(field)) != str(context[field]):
                raise Refusal(f"market {field} changed; keep recovery state and inspect configuration")
        if address(market.get("seller_note")) != context["seller_note"]:
            raise Refusal("market seller note changed")
        address(market.get("token_contract"), tc=True)
        if market.get("all_or_none") is not True:
            raise Refusal("auto replenishment requires an all-or-none market")
        if nonce is not None and number(market.get("nonce")) != nonce:
            raise Refusal("successor nonce differs from durable intent")

    def recover_provision(self, journal):
        predecessor = journal["market"]
        nonce = number(journal["next_nonce"])
        output = self.directory / f"market-{nonce}.json"
        current = read(self.market_path)
        if not output.exists():
            if current != predecessor:
                raise Refusal("market changed before provisioning; refusing another deployment")
            if journal["attempted"]:
                # A missing output does not establish that deploy failed. Resume
                # only when CLI's own durable handle identifies an active target.
                targets = []
                for path in (self.state / "deals").glob("*-seller.json"):
                    record = read(path)
                    candidate = record.get("market") or {}
                    if (candidate.get("nonce") == nonce
                            and address(candidate.get("seller_note")) == address(predecessor["seller_note"])):
                        targets.append(candidate)
                if len(targets) != 1:
                    raise Refusal("unresolved provision has no unique durable target; inspect journal before retry")
                self.validate_market(targets[0], journal["context"], nonce)
                active = self.receipt(targets[0])
                self.snapshot(targets[0], active)
            attempted_before_launch = journal["attempted"]
            journal["attempted"] = True
            save(self.journal_path, journal)
            self.event("provision_start", predecessor=predecessor["token_contract"], nonce=nonce)
            extra = ["--allow-unverified-model"] if os.environ.get("ALLOW_UNVERIFIED_MODEL", "0") == "1" else []
            # All numeric terms and the nonce are frozen before the first send.
            try:
                if read(self.market_path) != predecessor:
                    raise NotStarted("market changed before provision launch")
                provision_output = self.call([
                    "provision", "--data-dir", str(self.state), "--non-interactive",
                    "--note-addr", predecessor["seller_note"],
                    "--frame-model", predecessor["frame_model"], "--nonce", str(nonce),
                    "--price-per-tick", str(predecessor["price_per_tick"]),
                    "--max-ticks", str(predecessor["max_ticks"]), "--all-or-none",
                    "--policy", str(self.state / "policy.json"), "--output", str(output), *extra,
                ], capture=True)
            except NotStarted:
                journal["attempted"] = attempted_before_launch
                save(self.journal_path, journal)
                raise
            self.log.write(provision_output.decode("utf-8", errors="replace"))
            self.log.flush()
        successor = read(output)
        self.validate_market(successor, journal["context"], nonce)
        for field in ("model_hash", "inference_order_book", "root_model"):
            if successor.get(field) != predecessor.get(field):
                raise Refusal(f"successor {field} differs from predecessor")
        if address(successor["token_contract"], tc=True) == address(predecessor["token_contract"], tc=True):
            raise Refusal("successor cannot reuse predecessor TokenContract")
        receipt = self.receipt(successor)
        tick_size = self.snapshot(successor, receipt)
        if read(self.market_path) not in (predecessor, successor):
            raise Refusal("market changed during provisioning; refusing to overwrite it")
        # Keep the old manifest and the exact provision output for crash recovery.
        save(self.directory / f"previous-{number(predecessor['nonce'])}.json", predecessor)
        save(self.market_path, successor)
        journal = {"schema": 1, "context": journal["context"], "phase": "serving",
                   "market": successor, "tick_size": tick_size}
        save(self.journal_path, journal)
        self.event("successor_installed", token_contract=successor["token_contract"], nonce=nonce)
        return journal

    def run(self):
        environment = os.environ
        if (environment.get("OFFER_COUNT", "1") != "1"
                or environment.get("ALL_OR_NONE", "0") != "1"
                or environment.get("SUBSCRIPTION", "0") != "0"
                or environment.get("NONCE", "1") != "auto"):
            raise Refusal("auto replenishment requires OFFER_COUNT=1 ALL_OR_NONE=1 SUBSCRIPTION=0 NONCE=auto")
        market = read(self.market_path)
        context = {"network": environment.get("NETWORK", "shellnet"),
                   "frame_model": environment["FRAME_MODEL"],
                   "seller_note": address(market["seller_note"]),
                   "price_per_tick": number(environment["PRICE_PER_TICK"]),
                   "max_ticks": number(environment["MAX_TICKS"])}
        profit_note = environment.get("PROFIT_NOTE_ADDR", "")
        if profit_note:
            if (not re.fullmatch(r"0{63}4::[0-9a-fA-F]{64}", profit_note)
                    or address(profit_note) == context["seller_note"]):
                raise Refusal("PROFIT_NOTE_ADDR must be a different canonical system-DApp-4 PrivateNote")
            context["profit_note_addr"] = address(profit_note)
        if context["max_ticks"] < 2 or context["price_per_tick"] == 0:
            raise Refusal("auto replenishment requires MAX_TICKS>=2 and a positive price; probe-only one-tick use cannot be proven")
        self.validate_market(market, context)
        journal = read(self.journal_path) if self.journal_path.exists() else None
        if journal:
            if (journal.get("phase") == "serving" and journal.get("market") == market
                    and {key: value for key, value in journal.get("context", {}).items() if key != "profit_note_addr"}
                    == {key: value for key, value in context.items() if key != "profit_note_addr"}):
                # Older serving checkpoints can adopt collection without deleting
                # recovery files. Once collection/provision starts it is frozen.
                journal["context"] = context
                save(self.journal_path, journal)
            if journal.get("schema") != 1 or journal.get("context") != context:
                raise Refusal("configuration differs from durable replenishment intent")
            phase = journal.get("phase")
            if phase == "provisioning":
                self.validate_market(journal["market"], context)
            elif phase not in {"serving", "collecting", "collected"} or journal["market"] != market:
                raise Refusal("market differs from durable replenishment state")
        if self.has_other_seller_deal(market):
            # A provisioned market can be on disk before its receipt and serving checkpoint.
            # Recover live deals now, with new offers for the selected market held until activation.
            self.start_seller(market, hold=bool(journal and journal["phase"] == "provisioning"))
        if journal:
            in_place = False
            if self.seller is not None and journal.get("phase") in {"collecting", "provisioning"}:
                in_place = self.wait_for_market(market)
            if journal.get("phase") == "collecting":
                if read(self.market_path) != journal["market"]:
                    raise Refusal("market changed during profit collection")
                journal = self.collect_profit(journal)
            if journal.get("phase") == "provisioning":
                journal = self.recover_provision(journal)
                if in_place:
                    self.activate_market(journal["market"])
            if number(journal["tick_size"]) == 0:
                raise Refusal("invalid cached tick size")
        else:
            receipt = self.receipt(market)
            journal = {"schema": 1, "context": context, "phase": "serving", "market": market,
                       "tick_size": self.snapshot(market, receipt)}
            save(self.journal_path, journal)
        while not self.stopping:
            market = journal["market"]
            in_place = False
            # Also handles a crash after normal completion but before its receipt
            # check. A terminal receipt is never inferred from a zeroed status.
            receipt = self.receipt(market)
            terminal = receipt.get("terminal", {}).get("status") == "terminal"
            if not terminal or (self.seller is not None and self.completed(market, number(journal["tick_size"]), receipt)):
                in_place = self.wait_for_market(market)
                receipt = self.receipt(market)
            if not self.completed(market, number(journal["tick_size"]), receipt):
                self.event("not_replenished", reason="full normal settlement is not proven",
                           token_contract=market["token_contract"])
                return
            if profit_note and journal["phase"] != "collected":
                journal = self.collect_profit(journal, receipt)
            nonce = secrets.randbits(64)
            while (nonce == number(market["nonce"])
                   or (self.directory / f"market-{nonce}.json").exists()
                   or (self.directory / f"previous-{nonce}.json").exists()):
                nonce = secrets.randbits(64)
            journal.update(phase="provisioning", next_nonce=nonce, attempted=False)
            save(self.journal_path, journal)
            journal = self.recover_provision(journal)
            if in_place:
                self.activate_market(journal["market"])


def main():
    runner = Replenisher(sys.argv[1], sys.argv[2:])
    runner.directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    log_path = runner.root / "logs/replenish.log"
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with log_path.open("a", buffering=1) as runner.log, (runner.directory / "wrapper.lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            signal.signal(signal.SIGINT, runner.stop)
            signal.signal(signal.SIGTERM, runner.stop)
            runner.run()
        except (Refusal, OSError, ValueError, KeyError, TypeError, AttributeError, IndexError) as error:
            # A safety refusal is a clean stop: supervisord must not keep making
            # financial attempts under autorestart=unexpected.
            runner.event("stopped", reason=str(error))
            print(f"auto replenishment stopped: {error}; see {log_path}", file=sys.stderr)
        finally:
            runner.finish_seller()


if __name__ == "__main__":
    main()
