#!/usr/bin/env python3
"""Optional TC gas maintenance, owned by server.sh; never retries a money send."""
import argparse
import fcntl
import json
import os
from pathlib import Path
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request

UNIT = 1_000_000_000
SYSTEM = '0' * 63 + '4'


class Refusal(Exception):
    pass


def address(value, tc=False):
    if not isinstance(value, str):
        raise Refusal('missing address')
    if re.fullmatch(r'0:[a-fA-F0-9]{64}', value):
        value = (value[2:] if tc else SYSTEM) + '::' + value[2:]
    if not re.fullmatch(r'[a-fA-F0-9]{64}::[a-fA-F0-9]{64}', value):
        raise Refusal('invalid address')
    return value.lower()


def integer(value):
    if isinstance(value, bool) or not re.fullmatch(r'[0-9]+', str(value)):
        raise Refusal('expected unsigned integer')
    return int(value)


def shells(value):
    match = re.fullmatch(r'([0-9]+)(?:\.([0-9]{1,9}))?', str(value))
    if not match:
        raise Refusal('SHELL amount must be nonnegative with at most nine decimals')
    raw = int(match[1]) * UNIT + int((match[2] or '').ljust(9, '0'))
    if raw >= 2 ** 128:
        raise Refusal('SHELL amount exceeds uint128')
    return raw


def hex256(value):
    value = str(value).removeprefix('0x').lower()
    if not re.fullmatch(r'[0-9a-f]{64}', value):
        raise Refusal('invalid 256-bit identity')
    return value


def read(path):
    return json.loads(path.read_text())


def save(path, value):
    fd, tmp = tempfile.mkstemp(dir=path.parent, prefix=path.name + '.')
    try:
        with os.fdopen(fd, 'w') as out:
            json.dump(value, out); out.write('\n'); out.flush(); os.fsync(out.fileno())
        os.replace(tmp, path)
        directory = os.open(path.parent, os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        Path(tmp).unlink(missing_ok=True)


class Topup:
    def __init__(self, root):
        self.root = Path(root)
        self.state = self.root / 'state'
        self.directory = self.state / 'auto-topup'
        self.directory.mkdir(mode=0o700, exist_ok=True)
        self.cli = str(self.root / 'bin/tvm-cli')
        manifest = read(Path(os.environ['DEXDO_MANIFEST']))
        self.network = manifest['network']
        self.endpoint = manifest['endpoint'].rstrip('/')
        self.superroot = address(manifest['superroot'])
        self.note_reserve = shells(os.environ.get('TC_TOPUP_NOTE_RESERVE_SHELL', ''))
        self.threshold = shells(os.environ.get('TC_TOPUP_THRESHOLD_SHELL', ''))
        if not 0 < self.threshold <= (2 ** 128 - 1) // 10:
            raise Refusal('TC threshold must be positive and its tenfold target must fit uint128')
        self.interval = integer(os.environ.get('TC_TOPUP_INTERVAL_SECONDS', ''))
        if not self.interval:
            raise Refusal('require positive check interval')
        self.abi = self.state / 'abi'
        self.stopping = threading.Event()
        self.log = (self.root / 'logs/auto-topup.log').open('a')
        self.pending = self.directory / 'pending.json'
        self.seller = None

    def event(self, event, **fields):
        print(json.dumps({'time_unix': int(time.time()), 'event': event, **fields}),
              file=self.log, flush=True)

    def command(self, args):
        try:
            result = subprocess.run([self.cli, '-j', '-u', self.endpoint, *args],
                                    capture_output=True, text=True, timeout=30)
            if result.returncode:
                raise Refusal('tvm-cli operation failed; details suppressed to protect keys')
            return json.loads(result.stdout)
        except (subprocess.TimeoutExpired, ValueError, OSError):
            raise Refusal('tvm-cli result unavailable; no automatic resend') from None

    def getter(self, account, abi, method, params=None):
        args = ['runx', '--addr', account, '--abi', str(self.abi / (abi + '.abi.json')),
                '-m', method]
        if params is not None:
            args += [json.dumps(params)]
        return self.command(args)

    def fields(self, account, abi):
        return self.command(['decode', 'account', 'data', '--addr', account,
                             '--abi', str(self.abi / (abi + '.abi.json'))])

    def account(self, account):
        value = self.command(['account', account])
        if value.get('acc_type') != 'Active':
            raise Refusal('account is not active')
        return value

    def code_identity(self, account):
        init = self.command(['decode', 'stateinit', account])
        return hex256(init['code_hash']), integer(init['code_depth'])

    def balance(self, account):
        return integer(self.account(account).get('ecc_balance', {}).get('2', '0'))

    def query(self, query, variables):
        payload = json.dumps({'query': query, 'variables': variables}).encode()
        req = urllib.request.Request(self.endpoint + '/graphql', data=payload,
                                     headers={'Content-Type': 'application/json', 'User-Agent': 'dexdo-tc-auto-topup/1'})
        try:
            with urllib.request.urlopen(req, timeout=30) as response:
                result = json.load(response)
            if result.get('errors') or result.get('error') or not result.get('data'):
                raise Refusal('funding history unavailable; pending transfer kept')
            return result['data']['blockchain']
        except (OSError, ValueError, KeyError):
            raise Refusal('funding history unavailable; pending transfer kept') from None

    def confirm_pending(self):
        """Only the exact funding transaction and confirmed child delivery unblock a send."""
        plan = read(self.pending)
        if plan.get('network') != self.network or plan.get('endpoint') != self.endpoint:
            raise Refusal('pending transfer network differs; preserve journal')
        if not plan.get('transaction_hash'):
            raise Refusal('funding outcome unknown; operator must reconcile pending.json')
        root = self.query('query($hash:String!){blockchain{message(hash:$hash){'
                          'id dst dst_transaction{id status aborted out_msgs '
                          'compute{success exit_code} action{success result_code no_funds}}}}}',
                          {'hash': plan['message_hash']})['message']
        if (not root or root.get('id', '').removeprefix('message/') != plan['message_hash']
                or address(root.get('dst')) != plan['note']):
            raise Refusal('funding root message unavailable or mismatched; pending kept')
        tx = root.get('dst_transaction') or {}
        if tx.get('id', '').removeprefix('transaction/') != plan['transaction_hash']:
            raise Refusal('funding transaction identity mismatch; pending kept')
        if tx.get('status') not in [3, 'Finalized']:
            raise Refusal('funding transaction not finalized; pending kept')
        if tx.get('aborted') is True and tx.get('out_msgs') == []:
            self.event('funding_rejected', token_contract=plan['tc'])
            os.replace(self.pending, self.directory / ('rejected-' + plan['transaction_hash'] + '.json'))
            return
        if tx.get('aborted') is not False:
            raise Refusal('funding transaction not successful; pending kept')
        if tx.get('compute', {}).get('success') is not True or tx.get('action', {}).get('success') is not True:
            raise Refusal('funding actions unconfirmed; pending kept')
        outputs = tx.get('out_msgs', [])
        if len(outputs) != 1:
            raise Refusal('funding output identity ambiguous; pending kept')
        msg = self.query('query($hash:String!){blockchain{message(hash:$hash){'
                         'id boc dst_transaction{id status aborted compute{success exit_code}'
                         'action{success result_code no_funds}}}}}',
                         {'hash': outputs[0]})['message']
        if not msg or msg.get('id', '').removeprefix('message/') != outputs[0]:
            raise Refusal('funding delivery unavailable; pending kept')
        decoded = self.command(['decode', 'msg', msg['boc'], '--abi', str(self.abi / 'PrivateNote.abi.json')])
        header = decoded.get('Header', {})
        if (decoded.get('Type') != 'internal message'
                or address(header.get('source')) != plan['note']
                or address(header.get('destination'), tc=True) != plan['tc']
                or header.get('bounced') != 'false'
                or integer(header.get('value', {}).get('other', {}).get('2', 0)) != plan['amount']):
            raise Refusal('funding output destination or amount mismatch; pending kept')
        delivered = msg.get('dst_transaction') or {}
        if delivered.get('status') not in [3, 'Finalized'] or delivered.get('aborted') is not False:
            raise Refusal('TC funding arrival not finalized; pending kept')
        self.event('funding_confirmed', token_contract=plan['tc'], amount_raw=plan['amount'])
        archive = self.directory / ('confirmed-' + plan['transaction_hash'] + '.json')
        os.replace(self.pending, archive)
        fd = os.open(self.directory, os.O_DIRECTORY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)

    def candidates(self):
        for path in sorted((self.state / 'deals').glob('deal-*-seller.json')):
            try:
                record = read(path)
                if record.get('role') != 'seller' or record.get('network') != self.network or record.get('provision_pending'):
                    continue
                market = record['market']
                tc = address(record['token_contract'], tc=True)
                note = address(record['note_addr'])
                if address(market['token_contract'], tc=True) != tc or address(market['seller_note']) != note:
                    raise Refusal('handle market identity mismatch')
                bare = tc.split('::')[1]
                cursor_path = self.state / 'deals/seller-watch' / ('deal-0-' + bare + '.cursor.json')
                cursor = read(cursor_path) if cursor_path.exists() else {}
                s = self.getter(tc, 'TokenContract', 'getState')
                posted = self.getter(tc, 'TokenContract', 'getOffer')['offerPosted']
                if (any(type(s.get(field)) is not bool for field in ['funded', 'opened', 'disputed'])
                        or type(posted) is not bool):
                    raise Refusal('deal state is incomplete; no funding allowed')
                pending_path = self.state / 'deals/seller-watch' / (bare + '.sell.json')
                pending = read(pending_path) if pending_path.exists() else None
                unused_candidate = (not cursor.get('unsold_retired', False) and pending is not None
                                    and pending.get('accepted_order_id') is None)
                if s.get('funded') is True or s.get('opened') is True or posted is True or unused_candidate:
                    yield tc, note, market
            except (Refusal, OSError, ValueError, KeyError, TypeError):
                self.event('candidate_unreadable', handle=path.name)

    def verified_owner(self, tc, note, market):
        seller = self.getter(tc, 'TokenContract', 'getSeller')
        pubkey = hex256(seller['sellerPubkey']); nonce = integer(seller['nonce'])
        if nonce >= 2 ** 64:
            raise Refusal('invalid nonce')
        details = self.getter(note, 'PrivateNote', 'getDetails')
        if hex256(details['ephemeralPubkey']) != pubkey or details.get('busyAddress') is not None:
            raise Refusal('note owner differs or note busy')
        root = address(seller['rootModelAddress'])
        if root != address(market['root_model']):
            raise Refusal('RootModel mismatch')
        fields = self.fields(note, 'PrivateNote')
        root_fields = self.fields(root, 'RootModel')
        root_hash, root_depth = self.code_identity(root)
        tc_hash, tc_depth = self.code_identity(tc)
        if (hex256(root_fields['_ownerPubkey']) != pubkey
                or hex256(root_fields['_pubkey']) != pubkey
                or address(root_fields['_superRootAddress']) != self.superroot
                or hex256(fields['_rootModelCodeHash']) != root_hash
                or hex256(fields['_tokenContractCodeHash']) != tc_hash
                or integer(fields['_rootModelCodeDepth']) != root_depth
                or integer(fields['_tokenContractCodeDepth']) != tc_depth):
            raise Refusal('note embedded code generation differs from TC/RootModel')
        destination = self.getter(root, 'RootModel', 'getTokenContractAddress',
                                  {'sellerPubkey': '0x' + pubkey, 'nonce': str(nonce)})['value0']
        if address(destination, tc=True) != tc:
            raise Refusal('deterministic funding destination mismatch')
        pool_path = self.state / 'pn_pool.json'
        if pool_path.stat().st_mode & 0o077:
            raise Refusal('note pool must be owner-only')
        matches = [n for n in read(pool_path)['notes'] if address(n.get('address')) == note]
        if len(matches) != 1:
            raise Refusal('note key not uniquely resolved')
        return nonce, pubkey, hex256(matches[0]['owner_secret_key_hex'])

    def once(self, dry_run=False):
        if self.pending.exists():
            self.confirm_pending()
        for tc, note, market in self.candidates():
            if self.stopping.is_set():
                return
            try:
                balance = self.balance(tc)
                if balance >= self.threshold:
                    continue
                nonce, public, secret = self.verified_owner(tc, note, market)
                amount = 10 * self.threshold - balance
                if amount >= 2 ** 128:
                    raise Refusal('funding amount exceeds uint128')
                if self.balance(note) < amount + self.note_reserve:
                    self.event('note_reserve_low', token_contract=tc, note=note)
                    continue
                self.event('topup_needed', token_contract=tc, note=note, amount_raw=amount, dry_run=dry_run)
                if dry_run:
                    continue
                # Persist before the money command. A crash before receipt persistence blocks
                # future sends instead of risking a second transfer.
                plan = {'network': self.network, 'endpoint': self.endpoint, 'tc': tc,
                        'note': note, 'amount': amount, 'nonce': nonce, 'phase': 'submitting'}
                if self.stopping.is_set() or (self.seller is not None and self.seller.poll() is not None):
                    return
                save(self.pending, plan)
                fd, key_path = tempfile.mkstemp(dir=self.directory, prefix='signer-')
                try:
                    with os.fdopen(fd, 'w') as out:
                        json.dump({'public': public, 'secret': secret}, out)
                    if self.stopping.is_set():
                        raise Refusal('shutdown before funding command; pending kept')
                    result = self.command(['callx', '--addr', note, '--abi', str(self.abi / 'PrivateNote.abi.json'),
                                           '--keys', key_path, '-m', 'fundDeployShell',
                                           json.dumps({'nonce': str(nonce), 'tcShell': str(amount)})])
                    if result.get('tx_hash') and result.get('message_hash'):
                        plan['message_hash'] = hex256(result['message_hash'])
                        plan['transaction_hash'] = hex256(result['tx_hash'])
                        save(self.pending, plan)
                finally:
                    Path(key_path).unlink(missing_ok=True)
                self.confirm_pending()
            except Refusal as error:
                self.event('topup_refused', token_contract=tc, reason=str(error))
                if self.pending.exists():
                    return


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('root')
    parser.add_argument('--dry-run', action='store_true')
    parser.add_argument('--once', action='store_true')
    parser.add_argument('--seller-command', nargs=argparse.REMAINDER, default=[])
    args = parser.parse_args()
    worker = Topup(args.root)
    lock = (worker.directory / 'worker.lock').open('a')
    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    child = None
    def stop(signum, _frame):
        worker.stopping.set()
        if child is not None and child.poll() is None:
            child.send_signal(signum)
    signal.signal(signal.SIGINT, stop)
    signal.signal(signal.SIGTERM, stop)
    if args.seller_command:
        child = subprocess.Popen(args.seller_command)
        worker.seller = child
    disabled = False
    try:
        while not worker.stopping.is_set() and (child is None or child.poll() is None):
            if not disabled:
                try:
                    worker.once(args.dry_run)
                except Exception as error:
                    # Maintenance is subordinate to delivery. Unknown schema/storage/logging
                    # failures disable spending, never terminate the serving child.
                    disabled = not isinstance(error, Refusal)
                    try:
                        worker.event('check_refused', reason=str(error) if isinstance(error, Refusal) else type(error).__name__)
                    except Exception:
                        disabled = True
                        print('TC auto-topup disabled: maintenance log unavailable', file=sys.stderr, flush=True)
            if args.once or (child is None and args.dry_run):
                break
            deadline = time.monotonic() + worker.interval
            while not worker.stopping.is_set() and time.monotonic() < deadline:
                if child is not None and child.poll() is not None:
                    worker.stopping.set()
                    break
                worker.stopping.wait(min(0.2, max(0, deadline - time.monotonic())))
    finally:
        if child is not None:
            child.wait()
    return child.returncode if child is not None else 0


if __name__ == '__main__':
    raise SystemExit(main())
