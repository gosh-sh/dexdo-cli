import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('topup', Path(__file__).parents[1] / 'files/auto-topup.py')
m = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(m)
TC = 'a' * 64 + '::' + 'a' * 64
NOTE = m.SYSTEM + '::' + 'b' * 64
ROOT = m.SYSTEM + '::' + 'c' * 64


class Checks(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        (self.root / 'state').mkdir(); (self.root / 'logs').mkdir()
        self.manifest = self.root / 'manifest.json'
        self.manifest.write_text(json.dumps({'network': 'shellnet', 'endpoint': 'https://chain.invalid', 'superroot': '0:' + 'c' * 64}))
        self.env = patch.dict(os.environ, {'DEXDO_MANIFEST': str(self.manifest), 'TC_TOPUP_INTERVAL_SECONDS': '30', 'TC_TOPUP_NOTE_RESERVE_SHELL': '10', 'TC_TOPUP_THRESHOLD_SHELL': '0.015'})
        self.env.start(); self.w = m.Topup(self.root); self.w.log.close(); self.w.log = io.StringIO()
        self.w.candidates = lambda: iter([(TC, NOTE, {'root_model': ROOT})])
        self.w.balance = lambda account: 5_000_000 if account == TC else 20_000_000_000
        self.w.verified_owner = lambda *args: (2**63 + 1, 'd' * 64, 'e' * 64)

    def tearDown(self):
        self.env.stop(); self.tmp.cleanup()

    def test_decimal_amounts_exact(self):
        self.assertEqual(m.shells('0.000000001'), 1)
        self.assertEqual(m.shells('12345678901234567890.123456789'), 12345678901234567890123456789)
        for bad in ['NaN', '-1', '0.0000000001', '']:
            with self.assertRaises(m.Refusal): m.shells(bad)

    def test_interval_reserve_and_threshold_required(self):
        with patch.dict(os.environ, {'TC_TOPUP_INTERVAL_SECONDS': '0'}):
            with self.assertRaises(m.Refusal): m.Topup(self.root)
        with patch.dict(os.environ, {'TC_TOPUP_NOTE_RESERVE_SHELL': ''}):
            with self.assertRaises(m.Refusal): m.Topup(self.root)

    def test_low_balance_topup_does_not_require_seller_log(self):
        self.assertFalse((self.root / 'logs/seller.log').exists())
        def submitted(args):
            self.assertEqual(args[0], 'callx')
            self.assertEqual(json.loads(args[-1])['tcShell'], '145000000')
            return {'tx_hash':'1'*64,'message_hash':'2'*64}
        self.w.command = submitted
        confirmed = []
        def confirm():
            confirmed.append(m.read(self.w.pending))
            self.w.pending.unlink()
        self.w.confirm_pending = confirm
        self.w.once()
        self.assertEqual(len(confirmed), 1)
        self.assertEqual(confirmed[0]['amount'], 145000000)

    def test_invalid_thresholds_refused_before_money(self):
        for value in ['', '0', 'NaN', '-1', '0.0000000001', str(2**128 // 10 // m.UNIT + 1)]:
            with self.subTest(value=value), patch.dict(os.environ, {'TC_TOPUP_THRESHOLD_SHELL':value}):
                with self.assertRaises(m.Refusal):m.Topup(self.root)

    def test_dry_run_reports_target_difference_without_send(self):
        self.w.command = lambda args: self.fail('dry run must not send')
        self.w.once(True)
        self.assertIn('145000000', self.w.log.getvalue())
        self.assertFalse(self.w.pending.exists())

    def test_equal_threshold_or_above_does_not_topup(self):
        self.w.command = lambda args: self.fail('must not spend')
        for balance in [15000000, 15000001, 150000000]:
            self.w.balance = lambda _, balance=balance: balance
            self.w.once(); self.assertFalse(self.w.pending.exists())

    def test_note_reserve_blocks_send(self):
        self.w.balance = lambda account: 5_000_000 if account == TC else 10_000_000_000
        self.w.once(); self.assertFalse(self.w.pending.exists())
        self.assertIn('note_reserve_low', self.w.log.getvalue())

    def test_prepared_before_send_and_ambiguous_send_not_repeated(self):
        calls = []
        def command(args):
            calls.append(args)
            self.assertEqual(m.read(self.w.pending)['amount'], 145_000_000)
            self.assertEqual(m.read(self.w.pending)['nonce'], 2**63 + 1)
            key = Path(args[args.index('--keys') + 1])
            self.assertEqual(key.stat().st_mode & 0o777, 0o600)
            raise m.Refusal('timeout')
        self.w.command = command
        self.w.once()
        with self.assertRaises(m.Refusal): self.w.once()
        self.assertEqual(len(calls), 1)
        self.assertTrue(self.w.pending.exists())
        self.assertEqual(list(self.w.directory.glob('signer-*')), [])

    def test_shutdown_before_send(self):
        def owner(*args):
            self.w.stopping.set()
            return 1, 'd' * 64, 'e' * 64
        self.w.verified_owner = owner
        self.w.once(); self.assertFalse(self.w.pending.exists())

    def test_confirm_requires_exact_destination_and_finalized_child(self):
        plan = {'network': 'shellnet', 'endpoint': self.w.endpoint, 'tc': TC, 'note': NOTE, 'amount': 145000000, 'transaction_hash': '1' * 64, 'message_hash': '2' * 64}
        tx = {'id': '1'*64, 'account_addr': NOTE, 'in_msg': '2'*64, 'status': 3, 'aborted': False, 'compute': {'success': True}, 'action': {'success': True}, 'out_msgs': ['3'*64]}
        msg = {'id': '3'*64, 'boc': 'opaque', 'dst_transaction': {'status': 3, 'aborted': False}}
        self.w.query = lambda q, v: {'message': {'id':'2'*64,'dst':NOTE,'dst_transaction':tx}} if v['hash']=='2'*64 else {'message':msg}
        decoded = {'Type':'internal message','Header':{'source':NOTE,'destination':TC,'bounced':'false','value':{'other':{'2':'145000000'}}}}
        self.w.command = lambda _: decoded
        m.save(self.w.pending, plan)
        decoded['Header']['destination'] = 'f'*64+'::'+'f'*64
        with self.assertRaises(m.Refusal):self.w.confirm_pending()
        self.assertTrue(self.w.pending.exists())
        decoded['Header']['destination'] = TC
        msg['dst_transaction']['status'] = 1
        with self.assertRaises(m.Refusal):self.w.confirm_pending()
        msg['dst_transaction']['status'] = 3
        self.w.confirm_pending()
        self.assertFalse(self.w.pending.exists())

    def test_confirm_refuses_unrelated_root_transaction(self):
        m.save(self.w.pending, {'network':'shellnet','endpoint':self.w.endpoint,'transaction_hash':'1'*64,'message_hash':'2'*64,'note':NOTE})
        self.w.query = lambda *_: {'message':{'id':'2'*64,'dst':ROOT,'dst_transaction':{'id':'1'*64}}}
        with self.assertRaises(m.Refusal):self.w.confirm_pending()

    def test_owner_and_note_generation_checks_before_send(self):
        self.w.verified_owner = m.Topup.verified_owner.__get__(self.w)
        self.w.code_identity = lambda a: ('1'*64, 8) if a == ROOT else ('2'*64, 18)
        values = {
            'getSeller': {'sellerPubkey':'0x'+'d'*64, 'nonce':str(2**63+1),'rootModelAddress':ROOT},
            'getDetails': {'ephemeralPubkey':'0x'+'d'*64,'busyAddress':None},
            'getTokenContractAddress': {'value0':TC},
        }
        self.w.getter = lambda account, abi, method, params=None: values[method]
        fields = {'_rootModelCodeHash':'1'*64,'_tokenContractCodeHash':'2'*64,'_rootModelCodeDepth':'8','_tokenContractCodeDepth':'18'}
        self.w.fields = lambda account, abi: fields if account == NOTE else {'_ownerPubkey':'d'*64,'_pubkey':'d'*64,'_superRootAddress':ROOT}
        pool=self.root/'state/pn_pool.json';pool.write_text(json.dumps({'notes':[{'address':NOTE,'owner_secret_key_hex':'e'*64}]}));pool.chmod(0o600)
        self.assertEqual(self.w.verified_owner(TC,NOTE,{'root_model':ROOT})[0],2**63+1)
        fields['_tokenContractCodeDepth']='19'
        with self.assertRaises(m.Refusal):self.w.verified_owner(TC,NOTE,{'root_model':ROOT})
        fields['_tokenContractCodeDepth']='18'
        values['getDetails']['ephemeralPubkey']='0x'+'f'*64
        with self.assertRaises(m.Refusal):self.w.verified_owner(TC,NOTE,{'root_model':ROOT})
        values['getDetails']['ephemeralPubkey']='0x'+'d'*64
        values['getTokenContractAddress']['value0']=m.SYSTEM+'::'+'a'*64
        with self.assertRaises(m.Refusal):self.w.verified_owner(TC,NOTE,{'root_model':ROOT})

    def test_candidates_refuse_unknown_and_retired_state(self):
        self.w.candidates = m.Topup.candidates.__get__(self.w)
        deals=self.root/'state/deals';deals.mkdir()
        watch=deals/'seller-watch';watch.mkdir()
        bare=TC.split('::')[1]
        (deals/('deal-0-'+bare+'-seller.json')).write_text(json.dumps({'role':'seller','network':'shellnet','token_contract':TC,'note_addr':NOTE,'provision_pending':False,'market':{'token_contract':TC,'seller_note':NOTE}}))
        pending=watch/(bare+'.sell.json');pending.write_text(json.dumps({'accepted_order_id':None}))
        state={};posted=False
        self.w.getter=lambda account,abi,method:state if method=='getState' else {'offerPosted':posted}
        self.assertEqual(list(self.w.candidates()),[])
        state.update(funded=False,opened=False,disputed=False)
        self.assertEqual(len(list(self.w.candidates())),1)
        (watch/('deal-0-'+bare+'.cursor.json')).write_text(json.dumps({'unsold_retired':True}))
        self.assertEqual(list(self.w.candidates()),[])
        state['funded']=True;state['opened']=True
        self.assertEqual(len(list(self.w.candidates())),1)
        state['funded']=False;state['opened']=False;pending.unlink()
        self.assertEqual(list(self.w.candidates()),[])
        posted=True
        self.assertEqual(len(list(self.w.candidates())),1)


if __name__ == '__main__':unittest.main()
