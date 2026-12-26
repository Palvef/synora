import importlib.util
import json
import lzma
import os
import subprocess
import tempfile
import threading
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest.mock import patch

SCRIPT=Path(__file__).resolve().parents[1]/'nix-channels.py'

def load(root):
    spec=importlib.util.spec_from_file_location('nix_channels_test',SCRIPT)
    mod=importlib.util.module_from_spec(spec)
    with patch.dict(os.environ,{'SYNORA_STORAGE':str(root),'NIX_MIRROR_RETAIN_DAYS':'14'}):
        spec.loader.exec_module(mod)
    return mod

class NixRetentionTests(unittest.TestCase):
    def test_slow_path_does_not_hold_back_other_download_slots(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            release = root / 'releases/new'
            release.mkdir(parents=True)
            (root / '.nixos.update').symlink_to('releases/new')
            (release / '.original-binary-cache-url').write_text('https://cache.example.test')
            (release / 'store-paths.xz').write_bytes(lzma.compress(b'/nix/store/abc-package\n'))
            mod = load(root)
            mod.THREADS = 2
            paths = [dict(path=f'/nix/store/{i}-test', url=f'nar/{i}') for i in range(25)]
            process = subprocess.CompletedProcess([], 0, json.dumps(paths).encode(), b'')
            last = threading.Event()
            seen = []

            def download(_url, dest):
                if dest.name == '0':
                    self.assertTrue(last.wait(2), 'second slot waited for the first batch')
                if dest.name == '24':
                    self.assertFalse((root / 'nixos').exists())
                    last.set()
                seen.append(dest.name)

            with patch.object(mod, 'download', side_effect=download), patch.object(
                mod.subprocess, 'run', return_value=process
            ):
                mod.update_channels(['nixos'])
            self.assertFalse(mod.failure)
            self.assertEqual((root / 'nixos').resolve(), release)
            self.assertCountEqual(seen, ['nix-cache-info'] + [
                name for i in range(25) for name in (str(i), f'{i}.narinfo')
            ])

    def test_path_info_timeout_is_bounded_and_retains_published_channel(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            release = root / 'releases/new'
            release.mkdir(parents=True)
            (root / 'releases/old').mkdir()
            (root / 'nixos').symlink_to('releases/old')
            (root / '.nixos.update').symlink_to('releases/new')
            (release / '.original-binary-cache-url').write_text('https://cache.nixos.org')
            (release / 'store-paths.xz').write_bytes(lzma.compress(b'/nix/store/abc-package\n'))
            mod = load(root)
            with patch.object(mod, 'download'), patch.object(
                mod.subprocess, 'run', side_effect=subprocess.TimeoutExpired('nix', 1)
            ) as run:
                mod.update_channels(['nixos'])
            self.assertTrue(mod.failure)
            self.assertTrue((root / '.nixos.update').is_symlink())
            self.assertEqual((root / 'nixos').resolve(), root / 'releases/old')
            self.assertEqual(run.call_count, 2)
            self.assertTrue(all(call.kwargs['timeout'] > 0 for call in run.call_args_list))

    def test_path_info_retries_a_stalled_batch_in_smaller_parts(self):
        with tempfile.TemporaryDirectory() as d:
            mod = load(Path(d))
            paths = [f'/nix/store/{i}-package'.encode() for i in range(8)]
            calls = []
            def path_info(args, **kwargs):
                self.assertGreater(kwargs['timeout'], 0)
                roots = [x for x in args if isinstance(x, bytes)]
                calls.append(roots)
                if len(calls) == 1:
                    raise subprocess.TimeoutExpired('nix', 1)
                return subprocess.CompletedProcess(args, 0, b'\n'.join(roots), b'')
            with patch.object(mod.subprocess, 'run', side_effect=path_info):
                results = list(mod.path_info_batches('file:///store', paths, json_output=False))
            self.assertEqual(len(results), 2)
            self.assertEqual(calls, [paths, paths[:4], paths[4:]])

    def test_first_sync_gc_is_empty_and_safe(self):
        with tempfile.TemporaryDirectory() as d:
            mod=load(Path(d))
            mod.garbage_collect()

    def test_failed_closure_never_deletes_existing_cache(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d);release=root/'releases'/'nixos-test@current';release.mkdir(parents=True)
            (release/'binary-cache-url').write_text('https://example.test/store')
            (release/'.sync-complete').touch()
            (release/'.released-time').write_text(datetime.now(timezone.utc).strftime('%Y-%m-%d %H:%M:%S'))
            (release/'store-paths.xz').write_bytes(lzma.compress(b'/nix/store/abc-package\n'))
            (root/'nixos-test').symlink_to('releases/nixos-test@current')
            store=root/'store';(store/'nar').mkdir(parents=True)
            (store/'abc.narinfo').write_text('URL: nar/abc.nar.xz\n')
            payload=store/'nar'/'abc.nar.xz';payload.write_bytes(b'existing')
            mod=load(root)
            with patch.object(mod.subprocess,'run',return_value=subprocess.CompletedProcess([],1,b'')),self.assertRaises(RuntimeError):
                mod.garbage_collect()
            with patch.object(mod.subprocess, 'run', side_effect=subprocess.TimeoutExpired('nix', 1)), self.assertRaises(RuntimeError):
                mod.garbage_collect()
            self.assertTrue(payload.exists())
            self.assertTrue((store/'abc.narinfo').exists())

    def test_failed_channel_update_is_not_reported_as_success(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            release = root/'releases'/'nixos-test@new'
            release.mkdir(parents=True)
            (release/'.original-binary-cache-url').write_text('https://cache.example.test')
            (release/'store-paths.xz').write_bytes(lzma.compress(b'/nix/store/abc-pkg\n'))
            (root/'.nixos-test.update').symlink_to('releases/nixos-test@new')
            mod = load(root)
            with patch.object(mod, 'download'), patch.object(mod.subprocess, 'run', return_value=subprocess.CompletedProcess([], 1, b'')):
                mod.update_channels(['nixos-test'])
            self.assertTrue(mod.failure)
            self.assertFalse((root/'nixos-test').exists())
            self.assertFalse((release/'.sync-complete').exists())

    def test_confirmed_official_missing_path_keeps_old_channel_and_warns(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d); release=root/'releases'/'nixos-test@new';release.mkdir(parents=True)
            old=root/'releases'/'nixos-test@old';old.mkdir()
            (root/'nixos-test').symlink_to('releases/nixos-test@old')
            path='/nix/store/'+'0'*32+'-removed'
            (release/'.original-binary-cache-url').write_text('https://cache.nixos.org')
            (release/'store-paths.xz').write_bytes(lzma.compress((path+'\n').encode()))
            (root/'.nixos-test.update').symlink_to('releases/nixos-test@new')
            mod=load(root)
            result=subprocess.CompletedProcess([],1,b'',f"error: path '{path}' is not valid\n".encode())
            from unittest.mock import Mock
            response=Mock(status_code=404)
            with patch.object(mod,'download'),patch.object(mod.subprocess,'run',return_value=result),patch.object(mod,'http_get',return_value=response) as get,patch('builtins.print') as output:
                mod.update_channels(['nixos-test'])
            self.assertFalse(mod.failure)
            self.assertEqual((root/'nixos-test').resolve(),old)
            self.assertFalse((release/'.sync-complete').exists())
            self.assertFalse((root/'.nixos-test.update').is_symlink())
            self.assertTrue((release/'.upstream-unavailable.json').is_file())
            get.assert_called_once_with('https://cache.nixos.org/'+'0'*32+'.narinfo',stream=True)
            self.assertTrue(any('SYNORA_STATUS=success_with_warnings' in str(call) for call in output.call_args_list))

            # Recheck this exact release before walking the full closure again.
            (root/'.nixos-test.update').symlink_to('releases/nixos-test@new')
            with patch.object(mod, 'download'), patch.object(mod.subprocess, 'run', return_value=result) as run, \
                    patch.object(mod, 'http_get', return_value=Mock(status_code=410)) as get, patch('builtins.print'):
                mod.update_channels(['nixos-test'])
            run.assert_not_called()
            get.assert_called_once_with('https://cache.nixos.org/'+'0'*32+'.narinfo', stream=True)
            self.assertEqual((root/'nixos-test').resolve(), old)
            self.assertFalse((root/'.nixos-test.update').is_symlink())

            # A non-missing response requires the normal checks, even if the
            # same release previously had a confirmed missing store path.
            (root/'.nixos-test.update').symlink_to('releases/nixos-test@new')
            with patch.object(mod, 'download'), patch.object(mod.subprocess, 'run', return_value=subprocess.CompletedProcess([], 0, b'[]')) as run, \
                    patch.object(mod, 'http_get', return_value=Mock(status_code=200)):
                mod.update_channels(['nixos-test'])
            run.assert_called_once()
            self.assertFalse((release/'.upstream-unavailable.json').exists())
            self.assertEqual((root/'nixos-test').resolve(), release)

    def test_transient_metadata_error_remains_failure(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d); release=root/'releases'/'nixos-test@new';release.mkdir(parents=True)
            path='/nix/store/'+'0'*32+'-temporary'
            (release/'.original-binary-cache-url').write_text('https://cache.nixos.org')
            (release/'store-paths.xz').write_bytes(lzma.compress((path+'\n').encode()))
            (root/'.nixos-test.update').symlink_to('releases/nixos-test@new')
            mod=load(root)
            result=subprocess.CompletedProcess([],1,b'',f"error: path '{path}' is not valid\n".encode())
            from unittest.mock import Mock
            with patch.object(mod,'download'),patch.object(mod.subprocess,'run',return_value=result),patch.object(mod,'http_get',return_value=Mock(status_code=503)):
                mod.update_channels(['nixos-test'])
            self.assertTrue(mod.failure)
            self.assertFalse((root/'nixos-test').exists())
            self.assertTrue((root/'.nixos-test.update').is_symlink())

    def test_missing_official_channel_does_not_block_other_channels(self):
        with tempfile.TemporaryDirectory() as d:
            root=Path(d); missing='/nix/store/'+'0'*32+'-removed'
            for name in ['missing','available']:
                release=root/'releases'/name;release.mkdir(parents=True)
                (release/'.original-binary-cache-url').write_text('https://cache.nixos.org')
                (release/'store-paths.xz').write_bytes(lzma.compress((missing+'\n').encode()))
                (root/('.'+name+'.update')).symlink_to('releases/'+name)
            mod=load(root)
            results=[subprocess.CompletedProcess([],1,b'',f"error: path '{missing}' is not valid\n".encode()),
                     subprocess.CompletedProcess([],0,b'[]',b'')]
            from unittest.mock import Mock
            with patch.object(mod,'download'),patch.object(mod.subprocess,'run',side_effect=results),patch.object(mod,'http_get',return_value=Mock(status_code=404)):
                mod.update_channels(['missing','available'])
            self.assertFalse(mod.failure)
            self.assertFalse((root/'missing').exists())
            self.assertTrue((root/'available').is_symlink())
            self.assertTrue((root/'releases'/'available'/'.sync-complete').exists())

    def test_non_official_store_errors_are_not_classified_as_removed(self):
        with tempfile.TemporaryDirectory() as d:
            mod=load(Path(d))
            error=("error: path '/nix/store/"+'0'*32+"-removed' is not valid").encode()
            with patch.object(mod,'http_get') as get:
                self.assertIsNone(mod.removed_official_path(error,'https://cache.example.test'))
                get.assert_not_called()

    def test_retention_keeps_published_and_recent_releases(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            store = root / 'store'
            (store / 'nar').mkdir(parents=True)
            now = datetime.now(timezone.utc)
            releases = {}
            for name, age in [('current', 30), ('recent', 10), ('expired', 20)]:
                release = root / 'releases' / ('nixos-test@' + name)
                release.mkdir(parents=True)
                (release / '.sync-complete').touch()
                (release / 'binary-cache-url').write_text('https://example.test/store')
                (release / '.released-time').write_text((now-timedelta(days=age)).strftime('%Y-%m-%d %H:%M:%S'))
                (release / 'store-paths.xz').write_bytes(lzma.compress(('/nix/store/'+name+'-pkg\n').encode()))
                (store / (name+'.narinfo')).write_text('URL: nar/'+name+'.nar.xz\n')
                (store / 'nar' / (name+'.nar.xz')).write_bytes(b'cache')
                releases[name] = release
            # Unreferenced narinfo can point to a NAR still used by the current channel.
            (store / 'alias.narinfo').write_text('URL: nar/current.nar.xz\n')
            (root/'nixos-test').symlink_to('releases/nixos-test@current')
            mod = load(root)
            def closure(args, **kwargs):
                return subprocess.CompletedProcess(args, 0, args[-1]+b'\n')
            with patch.object(mod.subprocess, 'run', side_effect=closure):
                mod.garbage_collect()
            for name in ['current', 'recent']:
                self.assertTrue(releases[name].exists())
                self.assertTrue((store/'nar'/(name+'.nar.xz')).exists())
            self.assertFalse(releases['expired'].exists())
            self.assertFalse((store/'nar'/'expired.nar.xz').exists())
            self.assertFalse((store/'alias.narinfo').exists())

    def test_interrupted_downloads_are_not_collected(self):
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            (root/'.nixos-test.update').symlink_to('releases/pending')
            (root/'store'/'nar').mkdir(parents=True)
            cached = root/'store'/'nar'/'partial.nar.xz'
            cached.write_bytes(b'cached')
            load(root).garbage_collect()
            self.assertTrue(cached.exists())

if __name__=='__main__': unittest.main()
