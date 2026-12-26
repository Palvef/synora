import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

HELPER = Path(__file__).resolve().parents[1] / 'helpers' / 'aosp_git.py'


class AospMirrorTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.source = self.root / 'source'
        self.mirror = self.root / 'mirror'
        self.git('init', str(self.source))
        self.git('-C', str(self.source), '-c', 'user.name=Test', '-c', 'user.email=test@example.org', 'commit', '--allow-empty', '-m', 'initial')
        self.git('-C', str(self.source), '-c', 'user.name=Test', '-c', 'user.email=test@example.org', 'tag', '-a', 'signed-release', '-m', 'release')
        self.git('-C', str(self.source), 'symbolic-ref', 'refs/heads/security-release', 'refs/tags/signed-release')
        self.git('init', '--bare', str(self.mirror))
        self.git('-C', str(self.mirror), 'remote', 'add', 'aosp', str(self.source))

    def git(self, *args):
        return subprocess.run(['git', *args], check=True, capture_output=True, text=True).stdout.strip()

    def fetch(self):
        command = ['python3', str(HELPER)] if HELPER.exists() else ['git']
        return subprocess.run(command + ['fetch', '--prune', 'aosp', '+refs/heads/*:refs/heads/*', '+refs/tags/*:refs/tags/*'], cwd=self.mirror, env={**os.environ, 'SYNORA_AOSP_REAL_GIT': shutil.which('git')}, capture_output=True, text=True)

    def test_non_commit_branch_preserves_upstream_object_and_prunes(self):
        result = self.fetch()
        self.assertEqual(result.returncode, 0, result.stderr)
        oid = self.git('-C', str(self.source), 'rev-parse', 'signed-release')
        self.assertEqual(self.git('-C', str(self.mirror), 'rev-parse', 'refs/heads/security-release'), oid)
        advertised = self.git('ls-remote', str(self.mirror))
        self.assertIn(oid + '\trefs/heads/security-release', advertised)
        self.assertNotIn('refs/synora/', advertised)
        self.git('-C', str(self.source), 'symbolic-ref', '--delete', 'refs/heads/security-release')
        self.assertEqual(self.fetch().returncode, 0)
        self.assertNotIn('security-release', self.git('ls-remote', str(self.mirror)))

    def test_fetch_failure_preserves_existing_branches(self):
        self.assertEqual(self.fetch().returncode, 0)
        before = self.git('-C', str(self.mirror), 'show-ref')
        self.git('-C', str(self.mirror), 'remote', 'set-url', 'aosp', str(self.root / 'missing'))
        self.assertNotEqual(self.fetch().returncode, 0)
        self.assertEqual(self.git('-C', str(self.mirror), 'show-ref'), before)

    def test_bitmap_maintenance_skips_repo_internals_and_bounds_repack(self):
        storage = self.root / 'android mirror'
        for name in ('git-repo.git', '.repo/internal.git', 'git-repo.git/objects/inner.git', 'group/path with spaces.git'):
            (storage / name).mkdir(parents=True, exist_ok=True)
        commands = self.root / 'calls'
        for program, code in {
            'git': """case "$1" in
                count-objects) echo 'count: 100' ;;
                repack) echo "$PWD $*" >> "$CALLS" ;;
            esac""",
            'du': 'echo "200000\t."',
        }.items():
            launcher = self.root / program
            launcher.write_text('#!/bin/sh\n' + code + '\n')
            launcher.chmod(0o700)
        env = dict(os.environ, PATH=str(self.root) + ':' + os.environ['PATH'], CALLS=str(commands),
                   REPO='/bin/true', HOME=str(self.root), TMPDIR=str(self.root),
                   SYNORA_STORAGE=str(storage), USE_BITMAP_INDEX='1')
        subprocess.run(['bash', str(HELPER.parents[1] / 'aosp.sh')], env=env, capture_output=True, check=True)
        calls = commands.read_text().splitlines()
        self.assertEqual(len(calls), 2)
        self.assertEqual({line.partition(' repack ')[0] for line in calls},
                         {str(storage / 'git-repo.git'), str(storage / 'group/path with spaces.git')})
        for line in calls:
            self.assertIn('--threads=2', line)
            self.assertIn('--window-memory=128m', line)

    def test_symbolic_branch_can_become_normal_commit_branch(self):
        self.assertEqual(self.fetch().returncode, 0)
        self.git('-C', str(self.source), 'symbolic-ref', '--delete', 'refs/heads/security-release')
        self.git('-C', str(self.source), 'branch', 'security-release')
        self.assertEqual(self.fetch().returncode, 0)
        self.assertEqual(self.git('-C', str(self.mirror), 'rev-parse', 'refs/heads/security-release'), self.git('-C', str(self.source), 'rev-parse', 'HEAD'))


class TransportRetryTests(unittest.TestCase):
    def test_transient_connect_failure_retries_then_succeeds(self):
        self.check_fetch([128, 0], [b'CONNECT tunnel failed, response 502', b''], 2, [2])

    def test_corrupt_object_is_not_retried(self):
        self.check_fetch([128], [b'error: inflate: data stream error'], 1, [])

    def test_retries_are_bounded(self):
        self.check_fetch([128] * 5, [b'Proxy CONNECT aborted'] * 5, 5, [2, 4, 8, 16])

    def check_fetch(self, codes, errors, calls, pauses):
        import importlib.util
        import io
        from unittest.mock import MagicMock, patch, call
        spec = importlib.util.spec_from_file_location('aosp_git_retry', HELPER)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        processes = []
        for code, error in zip(codes, errors):
            process = MagicMock()
            process.__enter__.return_value = process
            process.stderr = io.BytesIO(error)
            process.wait.return_value = code
            processes.append(process)
        with patch.object(module.subprocess, 'Popen', side_effect=processes) as start, patch.object(module.time, 'sleep') as sleep, patch.object(module.sys, 'stderr', new=io.StringIO()):
            result = module.fetch_with_retry('git', ['fetch', 'origin'])
        self.assertEqual(result, codes[-1])
        self.assertEqual(start.call_count, calls)
        self.assertEqual(sleep.call_args_list, [call(pause) for pause in pauses])
