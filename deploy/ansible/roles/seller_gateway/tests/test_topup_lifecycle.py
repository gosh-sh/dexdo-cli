import importlib.util
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time
import unittest

FILES=Path(__file__).parents[1]/'files'


class Lifecycle(unittest.TestCase):
    def test_default_and_combined_server_commands(self):
        with tempfile.TemporaryDirectory() as temp:
            root=Path(temp);(root/'bin').mkdir()
            (root/'server.sh').write_text((FILES/'server.sh').read_text())
            (root/'.env').write_text('FRAME_MODEL=test\nGATEWAY_LISTEN=0.0.0.0:10000\nGATEWAY_ADVERTISE=1.2.3.4:10000\nMAX_CONCURRENT_REQUESTS_PER_DEAL=16\n')
            capture=root/'capture'
            for name,text in [('id','#!/bin/sh\necho 0\n'),('python3','#!/bin/sh\nprintf "%s\\n" "$@" > "$CAPTURE"\n')]:
                path=root/'bin'/name;path.write_text(text);path.chmod(0o755)
            binary=root/'bin/dexdo';binary.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$CAPTURE"\n');binary.chmod(0o755)
            env={**os.environ,'PATH':str(root/'bin')+':'+os.environ['PATH'],'CAPTURE':str(capture)}
            subprocess.run(['bash',str(root/'server.sh'),'run'],env=env,check=True,capture_output=True)
            self.assertEqual(capture.read_text().splitlines()[0],'seller')
            subprocess.run(['bash',str(root/'server.sh'),'run','--auto-topup','--auto-replenish'],env=env,check=True,capture_output=True)
            text=capture.read_text()
            self.assertIn('auto-topup.py',text);self.assertIn('--seller-command',text);self.assertIn('auto-replenish.py',text)

    def test_explicit_shutdown_forwarded_and_runtime_fault_does_not_stop_seller(self):
        for failure in ['schema','log']:
            with self.subTest(failure=failure),tempfile.TemporaryDirectory() as temp:
                root=Path(temp);(root/'state').mkdir();(root/'logs').mkdir()
                manifest=root/'manifest.json';manifest.write_text(json.dumps({'network':'test','endpoint':'https://chain.invalid','superroot':'0:'+'c'*64}))
                child=root/'child.py'
                child.write_text('import signal,time,pathlib,sys\nsignal.signal(signal.SIGINT, lambda *_:sys.exit(0))\npathlib.Path(sys.argv[1]).write_text("ready")\nwhile True:time.sleep(.05)\n')
                runner=root/'runner.py'
                # Use the real main lifecycle; inject only the maintenance failure.
                runner.write_text('import importlib.util,sys\ns=importlib.util.spec_from_file_location("topup",sys.argv.pop(1));m=importlib.util.module_from_spec(s);s.loader.exec_module(m)\n'
                                  +'def fail(*a,**k):raise AttributeError("malformed upstream JSON")\n'
                                  +'m.Topup.once=fail\n'
                                  +('m.Topup.event=fail\n' if failure=='log' else '')
                                  +'raise SystemExit(m.main())\n')
                marker=root/'ready'
                env={**os.environ,'DEXDO_MANIFEST':str(manifest),'TC_TOPUP_INTERVAL_SECONDS':'30','TC_TOPUP_NOTE_RESERVE_SHELL':'10','TC_TOPUP_THRESHOLD_SHELL':'0.015'}
                process=subprocess.Popen([sys.executable,str(runner),str(FILES/'auto-topup.py'),str(root),'--seller-command',sys.executable,str(child),str(marker)],env=env,stdout=subprocess.DEVNULL,stderr=subprocess.PIPE)
                try:
                    deadline=time.monotonic()+5
                    while not marker.exists() and time.monotonic()<deadline:time.sleep(.02)
                    self.assertTrue(marker.exists())
                    time.sleep(.15)
                    self.assertIsNone(process.poll(),'maintenance failure terminated serving wrapper')
                    process.send_signal(signal.SIGINT)
                    self.assertEqual(process.wait(timeout=5),0,process.stderr.read().decode())
                finally:
                    if process.poll() is None:
                        process.send_signal(signal.SIGINT);process.wait(timeout=5)
                    process.stderr.close()


if __name__=='__main__':unittest.main()
