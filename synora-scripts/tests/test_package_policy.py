import sys
from pathlib import Path
import unittest
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'helpers'))
from package_policy import excluded, excluded_file, rsync_rules

class PackagePolicyTests(unittest.TestCase):
    def test_debian_dbg_suffix_is_specific_to_binary_debs(self):
        self.assertTrue(excluded_file('pool/c/ceph/ceph-base-dbg_19.2.8-1bookworm_amd64.deb'))
        self.assertFalse(excluded_file('ceph-dbg-tools_1_amd64.deb'))
        self.assertFalse(excluded_file('php-dbg-8.0-1.x86_64.rpm'))

    def test_indexed_packages_are_retained(self):
        for name in ['pcp-testsuite', 'php-dbg', 'podman-tests', 'postgresql-test',
                     'postgresql-test-rpm-macros', 'libfoo-dbgsym', 'kernel-debuginfo']:
            self.assertFalse(excluded(name), name)
        for name in ['pcp-testsuite-6.3.7-13.el9.x86_64.rpm', 'php-dbg-8.0-1.x86_64.rpm',
                     'libfoo-dbgsym_1.0_amd64.deb', 'libfoo_1.0_amd64.ddeb']:
            self.assertFalse(excluded_file(name), name)

    def test_rsync_keeps_indexed_packages_and_excludes_debug_directory(self):
        import shutil, subprocess, tempfile
        if not shutil.which('rsync'):
            self.skipTest('rsync is not installed')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src, dst = root/'src', root/'dst'
            src.mkdir()
            dst.mkdir()
            files = ['AppStream/Packages/p/pcp-testsuite-6.3.7-13.el9.x86_64.rpm',
                     'AppStream/Packages/p/php-dbg-8.0-1.x86_64.rpm',
                     'AppStream/debug/tree/package.rpm', 'AppStream/testing/package.rpm']
            filtered = ['pool/ceph-base-dbg_1_amd64.deb', 'AppStream/dbg/tree/package.rpm']
            for name in files + filtered:
                path = src/name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text('new')
            rules = Path(__file__).resolve().parents[1]/'helpers/package-filters.rules'
            subprocess.run(['rsync','-a','--delete','--filter','merge '+str(rules),
                            str(src)+'/',str(dst)+'/'],check=True)
            self.assertEqual(sorted(str(p.relative_to(dst)) for p in dst.rglob('*') if p.is_file()),
                             sorted(name for name in files if '/debug/' not in name))

    def test_rsync_rules_are_generated_from_shared_package_policy(self):
        path = Path(__file__).resolve().parents[1]/'helpers/package-filters.rules'
        self.assertEqual(path.read_text(), rsync_rules())
        from package_policy import file_patterns
        self.assertEqual(path.with_name('package-excludes.txt').read_text().splitlines(), file_patterns())

if __name__ == '__main__':
    unittest.main()
