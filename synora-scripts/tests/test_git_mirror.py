import os
from pathlib import Path
import subprocess
import tempfile
import unittest

HELPER = Path(__file__).resolve().parents[1] / "helpers/git_mirror.sh"


class GitMirrorTests(unittest.TestCase):
    def test_auto_maintenance_cannot_outlive_container(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "mirror.git"
            subprocess.run(["git", "init", "--bare", str(repo)], check=True, capture_output=True)
            subprocess.run(["git", "--git-dir", str(repo), "remote", "add", "origin", "unused"], check=True)
            result = subprocess.run(["bash", "-ec", '''
                source "$1"
                git_mirror_transfer() { printf '%s\\n' "$@"; return 1; }
                git_mirror_update unused "$2"
            ''', "bash", str(HELPER), str(repo)], capture_output=True, text=True)
            self.assertIn("gc.autoDetach=false", result.stdout)
            self.assertIn("maintenance.autoDetach=false", result.stdout)

    def test_bootstrap_and_configured_deadlines(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "mirror.git"
            subprocess.run(["git", "init", "--bare", str(repo)], check=True, capture_output=True)
            def deadline():
                return subprocess.check_output(["bash", "-c", 'source "$1"; git_mirror_timeout "$2"', "bash", str(HELPER), str(repo)], text=True).strip()
            self.assertEqual(deadline(), "6h")
            subprocess.run(["git", "--git-dir", str(repo), "config", "synora.syncTimeout", "12h"], check=True)
            self.assertEqual(deadline(), "12h")
            subprocess.run(["git", "--git-dir", str(repo), "config", "synora.syncTimeout", "0"], check=True)
            with self.assertRaises(subprocess.CalledProcessError):
                deadline()

    def test_unlimited_is_explicit_and_executes_git_without_a_timer(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "large.git"
            subprocess.run(["git", "init", "--bare", str(repo)], check=True, capture_output=True)
            subprocess.run(["git", "-C", str(repo), "config", "synora.syncTimeout", "unlimited"], check=True)
            result = subprocess.run(["bash", "-ec", """
                source "$1"
                duration=$(git_mirror_timeout "$2")
                test "$duration" = unlimited
                git() { echo "direct $*"; return 17; }
                git_mirror_transfer "$duration" remote update --prune
            """, "bash", str(HELPER), str(repo)], text=True, capture_output=True)
            self.assertEqual(result.returncode, 17, result.stderr)
            self.assertIn("direct remote update --prune", result.stdout)

    def test_local_mirror_and_incremental_deadline(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "source"
            mirror = Path(directory) / "mirror.git"
            subprocess.run(["git", "init", str(source)], check=True, capture_output=True)
            env = dict(os.environ, GIT_AUTHOR_NAME="Test", GIT_AUTHOR_EMAIL="test@example.com", GIT_COMMITTER_NAME="Test", GIT_COMMITTER_EMAIL="test@example.com")
            subprocess.run(["git", "-C", str(source), "commit", "--allow-empty", "-m", "initial"], check=True, capture_output=True, env=env)
            result = subprocess.run(["bash", "-ec", 'source "$1"; git_mirror_init "$2" "$3"; git_mirror_update "$2" "$3"; git_mirror_timeout "$3"', "bash", str(HELPER), str(source), str(mirror)], check=True, text=True, capture_output=True)
            self.assertTrue(result.stdout.rstrip().endswith("1h"), result.stdout)
            subprocess.run(["git", "--git-dir", str(mirror), "fsck", "--full"], check=True, capture_output=True)

    def test_transfer_timeout_remains_failure(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory) / "mirror.git"
            subprocess.run(["git", "init", "--bare", str(repo)], check=True, capture_output=True)
            subprocess.run(["git", "--git-dir", str(repo), "remote", "add", "origin", "unused"], check=True)
            result = subprocess.run(["bash", "-ec", 'source "$1"; git_mirror_transfer() { return 124; }; git_mirror_update unused "$2"', "bash", str(HELPER), str(repo)], capture_output=True, text=True)
            self.assertEqual(result.returncode, 124)
            self.assertIn("rc=124", result.stdout)
            self.assertNotIn("DONE", result.stdout)
