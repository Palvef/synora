import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


class TailscaleTests(unittest.TestCase):
    def test_sync_both_apt_trees_and_propagate_failure(self):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            script = root / 'tailscale.sh'
            shutil.copyfile(Path(__file__).resolve().parents[1] / script.name, script)
            helper = root / 'apt-sync.py'
            helper.write_text('#!/bin/sh\necho "$SYNORA_REPOSITORY $*"\nexit "${FAIL:-0}"\n')
            helper.chmod(0o755)
            env = dict(os.environ, SYNORA_UPSTREAM='https://test.invalid/tailscale/', SYNORA_STORAGE=str(root))
            result = subprocess.run(['bash', script], env=env, capture_output=True, text=True, check=True)
            for distro in ('debian', 'ubuntu'):
                self.assertIn(f'tailscale --delete https://test.invalid/tailscale/{distro} @auto @auto @auto {root}/{distro}', result.stdout)
            failed = subprocess.run(['bash', script], env=dict(env, FAIL='1'), capture_output=True)
            self.assertNotEqual(failed.returncode, 0)
