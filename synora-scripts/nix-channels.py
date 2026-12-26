#!/usr/bin/env python3
import hashlib
import json
import logging
import lzma
import minio
import os
import pytz
import re
import requests
import subprocess
import sys
import shutil
import threading
import urllib3

from pyquery import PyQuery as pq
from datetime import datetime, timedelta
from pathlib import Path
from concurrent.futures import ThreadPoolExecutor

from minio.credentials import Credentials, Static

from urllib3.util.retry import Retry
from urllib.parse import urlsplit

### Config

if len(sys.argv) > 1 and sys.argv[1] == '--ustc':
    # Mode for https://github.com/ustclug/ustcmirror-images
    UPSTREAM_URL = os.getenv("NIX_MIRROR_UPSTREAM", 'https://nixos.org/channels')
    MIRROR_BASE_URL = os.getenv("NIX_MIRROR_BASE_URL", 'https://mirrors.ustc.edu.cn/nix-channels')
    WORKING_DIR = os.getenv("TO", 'working-channels')
else:
    UPSTREAM_URL = os.getenv("SYNORA_UPSTREAM", 'https://nixos.org/channels')
    MIRROR_BASE_URL = os.getenv("MIRROR_BASE_URL", 'https://mirrors.tuna.tsinghua.edu.cn/nix-channels')
    WORKING_DIR = os.getenv("SYNORA_STORAGE", 'working-channels')

PATH_BATCH = int(os.getenv('NIX_MIRROR_PATH_BATCH', 2048))
PATH_TIMEOUT = int(os.getenv('NIX_MIRROR_PATH_TIMEOUT', 300))
THREADS = int(os.getenv('NIX_MIRROR_THREADS', 10))
if min(PATH_BATCH, PATH_TIMEOUT, THREADS) <= 0:
    raise ValueError('Nix batch size, path timeout and thread count must be positive')
DELETE_OLD = os.getenv('NIX_MIRROR_DELETE_OLD', '1') == '1'
RETAIN_DAYS = float(os.getenv('NIX_MIRROR_RETAIN_DAYS', 14))
if RETAIN_DAYS <= 0:
    raise ValueError('NIX_MIRROR_RETAIN_DAYS must be positive')
CLONE_SINCE_DAYS = float(os.getenv('NIX_MIRROR_CLONE_SINCE_DAYS', 360))

STORE_DIR = 'store'
RELEASES_DIR = 'releases'

# Channels that have not updated since migration to Netlify [1] are assumed to
# be too old and defunct.
#
# [1]: https://discourse.nixos.org/t/announcement-moving-nixos-org-to-netlify/6212
CLONE_SINCE = datetime.now(pytz.utc) - timedelta(days=CLONE_SINCE_DAYS)
TIMEOUT = 60

working_dir = Path(WORKING_DIR)

# Keep the `nix copy` cache database under the repository's private cache directory.
os.environ['XDG_CACHE_HOME'] = str((working_dir / '.cache').resolve())

nix_store_dest = f'file://{(working_dir / STORE_DIR).resolve()}'

binary_cache_url = f'{MIRROR_BASE_URL}/{STORE_DIR}'

session = requests.Session()
retries = Retry(total=5, backoff_factor=1, status_forcelist=[ 502, 503, 504 ])
retry_adapter = requests.adapters.HTTPAdapter(max_retries=retries)
session.mount('http://', retry_adapter)
session.mount('https://', retry_adapter)

logging.basicConfig(
    level=logging.INFO,
    format='[%(asctime)s] %(levelname)-8s %(message)s'
)

# Set this to True if some sub-process failed
# Don't forget 'global failure'
failure = False

def http_get(*args, **kwargs):
    return session.get(*args, timeout=TIMEOUT, **kwargs)

# Adapted from anaconda.py

def file_sha256(dest):
    m = hashlib.sha256()
    with dest.open('rb') as f:
        while True:
            buf = f.read(1*1024*1024)
            if not buf:
                break
            m.update(buf)
    return m.hexdigest()

def atomic_write_file(dest, contents):
    tmp_dest = dest.parent / f'.{dest.name}.tmp'
    with tmp_dest.open('w') as f:
        f.write(contents)
    tmp_dest.rename(dest)

class WrongSize(RuntimeError):
    def __init__(self, expected, actual):
        super().__init__(f'Wrong file size: expected {expected}, actual {actual}')
        self.actual = actual
        self.expected = expected

def download(url, dest):
    dest.parent.mkdir(parents=True, exist_ok=True)
    download_dest = dest.parent / f'.{dest.name}.tmp'

    retry = retries

    while True:
        with http_get(url, stream=True) as res:
            res.raise_for_status()
            try:
                with download_dest.open('wb') as f:
                    for chunk in res.iter_content(chunk_size=1024 * 1024):
                        if chunk:
                            f.write(chunk)
                actual_size = download_dest.stat().st_size
                if 'Content-Length' in res.headers:
                    expected_size = int(res.headers['Content-Length'])
                    if actual_size != expected_size:
                        raise WrongSize(expected=expected_size, actual=actual_size)

                break
            except (requests.exceptions.ConnectionError, WrongSize) as e:
                logging.warning(e)
                next_retry = retry.increment(
                    method='GET',
                    url=url,
                    error=e
                )
                if next_retry is None:
                    global failure
                    failure = True
                    raise e
                else:
                    retry = next_retry
                    logging.warning(f'Retrying download: {retry}')

    download_dest.rename(dest)

credentials = Credentials(provider=Static())
proxy = os.getenv('HTTPS_PROXY') or os.getenv('https_proxy')
http_client = urllib3.ProxyManager(proxy) if proxy else urllib3.PoolManager()
client = minio.Minio('s3.amazonaws.com', credentials=credentials, http_client=http_client)

def get_channels():
    return [
        (x.object_name, x.last_modified)
        for x in client.list_objects_v2('nix-channels')
        if re.fullmatch(r'(nixos|nixpkgs)-.+[^/]', x.object_name)
    ]

def clone_channels():
    logging.info(f'- Fetching channels')

    channels_to_update = []

    working_dir.mkdir(parents=True, exist_ok=True)

    for channel, chan_updated in get_channels():
        chan_path = working_dir / channel

        # Old channels, little value in cloning and format changes
        if chan_updated < CLONE_SINCE:
            continue

        chan_obj = client.get_object('nix-channels', channel)
        try:
            chan_location = chan_obj.headers['x-amz-website-redirect-location']
        finally:
            chan_obj.close()
            chan_obj.release_conn()

        chan_release = chan_location.split('/')[-1]

        release_target = f'{RELEASES_DIR}/{channel}@{chan_release}'

        release_path = working_dir / release_target

        if chan_path.is_symlink() \
            and os.readlink(str(chan_path)) == release_target:
            continue

        chan_path_update = working_dir / f'.{channel}.update'

        if chan_path_update.is_symlink() \
            and os.readlink(str(chan_path_update)) == release_target:
            channels_to_update.append(channel)
            logging.info(f'  - {channel} ready to update to {chan_release}')
            continue

        logging.info(f'  - {channel} -> {chan_release}')

        release_res = http_get(chan_location)
        if release_res.status_code == 404:
            logging.warning(f'    - Not found')
            continue

        release_res.raise_for_status()
        node = pq(release_res.text)

        tagline = node('p').text()

        # Examples:
        #
        # Released on yyyy-mm-dd hh:mm:ss UTC from Git commit ...
        # Released on yyyy-mm-dd hh:mm:ss from ...
        tagline_res = re.match(r'^Released on (.+?) (?:UTC )?from', tagline)

        if tagline_res is None:
            logging.warning(f'    - Invalid tagline: {tagline}')
            continue

        released_time = tagline_res[1]

        release_path.mkdir(parents=True, exist_ok=True)

        with (release_path / '.released-time').open('w') as f:
            f.write(released_time)

        logging.info(f'    - Downloading files')

        has_hash_fail = False

        for row in node('tr'):
            td = pq(row)('td')
            if len(td) != 3:
                continue
            file_name, _file_size, file_hash = (pq(x).text() for x in td)

            if file_name.endswith('.ova') or file_name.endswith('.iso'):
                # Skip images
                pass
            elif (release_path / file_name).exists() \
                and file_sha256(release_path / file_name) == file_hash:
                logging.info(f'      - {file_name} (existing)')
            else:
                if file_name == 'binary-cache-url':
                    logging.info(f'      - binary-cache-url (redirected)')
                    dest = '.original-binary-cache-url'
                else:
                    logging.info(f'      - {file_name}')
                    dest = file_name

                download(f'{chan_location}/{file_name}', release_path / dest)
                if file_sha256(release_path / dest) != file_hash:
                    global failure
                    failure = True

                    has_hash_fail = True
                    logging.error(f'        Wrong hash!')
                    logging.error(f'        - expected {file_hash}')
                    logging.error(f'        - got      {hash}')

        logging.info('    - Writing binary-cache-url')
        (release_path / 'binary-cache-url').write_text(binary_cache_url)

        if has_hash_fail:
            logging.warning('    - Found bad files. Not updating symlink.')
        else:
            channels_to_update.append(channel)
            if chan_path_update.exists():
                chan_path_update.unlink()
            chan_path_update.symlink_to(release_target)

            logging.info(f'    - Symlink updated')

    return channels_to_update

def hash_part(path):
    return path.split('/')[-1].split('-', 1)[0]

def removed_official_path(stderr, cache_url):
    """Only an explicit official 404/410 permits abandoning a channel update."""
    text = (stderr or b'').decode('utf-8', errors='replace')
    match = re.search(r"path '([^'\n]+)' is not valid", text)
    return confirm_removed_path(match.group(1), cache_url) if match else None

def confirm_removed_path(path, cache_url):
    if urlsplit(cache_url).hostname != 'cache.nixos.org' or not isinstance(path, str):
        return None
    if not re.fullmatch(r"/nix/store/[0-9abcdfghijklmnpqrsvwxyz]{32}-[^/\n]+", path):
        return None
    try:
        response = http_get(f'{cache_url}/{hash_part(path)}.narinfo', stream=True)
        try:
            return path if response.status_code in (404, 410) else None
        finally:
            response.close()
    except requests.exceptions.RequestException:
        return None

def still_unavailable(release, channel, cache_url):
    # A previously removed path is a hint, never a permanent negative cache.
    # Require a fresh 404/410 for this exact release before skipping its closure.
    try:
        hint = json.loads((release / '.upstream-unavailable.json').read_text())
    except (OSError, ValueError):
        return None
    if not isinstance(hint, dict) or hint.get('channel') != channel or hint.get('source') != cache_url:
        return None
    return confirm_removed_path(hint.get('path'), cache_url)

def path_info_batches(store, paths, *, json_output):
    """Bound each Nix subprocess, including the local closure walk before GC."""
    cmd = ['nix', 'path-info', '--store', store, '--recursive']
    if json_output:
        cmd.append('--json')

    def query(batch):
        return subprocess.run(cmd + batch, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, timeout=PATH_TIMEOUT)

    for start in range(0, len(paths), PATH_BATCH):
        batch = paths[start:start + PATH_BATCH]
        if start == 0 or json_output:
            logging.info('    - Checking paths %d-%d of %d', start + 1, start + len(batch), len(paths))
        try:
            yield query(batch)
        except subprocess.TimeoutExpired:
            # A stalled Nix worker can block forever on its internal pipe.
            # subprocess.run has killed and reaped it before we retry.
            logging.warning('    - nix path-info timed out after %ds; retrying in smaller batches',
                            PATH_TIMEOUT)
            step = max(1, (len(batch) + 1) // 2)
            for offset in range(0, len(batch), step):
                try:
                    yield query(batch[offset:offset + step])
                except subprocess.TimeoutExpired:
                    yield subprocess.CompletedProcess(cmd, 124, b'', b'nix path-info retry timed out')
                    return


def update_channels(channels):
    global failure
    logging.info(f'- Updating binary cache')

    has_cache_info = False
    unavailable = []

    for channel in channels:
        logging.info(f'  - {channel}')

        chan_path = working_dir / channel
        chan_path_update = working_dir / f'.{channel}.update'

        upstream_binary_cache = (chan_path_update / '.original-binary-cache-url').read_text()
        upstream_binary_cache = upstream_binary_cache.rstrip('/')
        removed_path = still_unavailable(chan_path_update, channel, upstream_binary_cache)
        if removed_path:
            logging.warning(f'    - Official cache still missing {removed_path}; retaining published channel')
            chan_path_update.unlink()
            unavailable.append(channel)
            continue

        # All the channels should have https://cache.nixos.org as binary cache
        # URL. We download nix-cache-info here (once per sync) to avoid
        # hard-coding it, and in case it changes.
        if not has_cache_info:
            info_file = 'nix-cache-info'
            logging.info(f'    - Downloading {info_file}')
            download(
                f'{upstream_binary_cache}/{info_file}',
                working_dir / STORE_DIR / info_file
            )
            has_cache_info = True

        with lzma.open(str(chan_path_update / 'store-paths.xz')) as f:
            paths = [ path.rstrip() for path in f ]

        logging.info(f'    - {len(paths)} paths listed')

        todo = []
        seen_paths = set()
        channel_failure = False

        # Workaround to temporarily fix https://github.com/tuna/issues/issues/1855
        paths = [
            path
            for path in paths
            if b'texlive-2022-env-man' not in path
                and b'texlive-2022-env-info' not in path
        ]

        for process in path_info_batches(upstream_binary_cache, paths, json_output=True):
            if process.returncode != 0:
                removed_path = removed_official_path(process.stderr, upstream_binary_cache)
                if removed_path:
                    logging.warning(f'    - Official cache removed {removed_path}; retaining published channel')
                else:
                    channel_failure = True
                    logging.error(f'    - Error status: {process.returncode}; {(process.stderr or b"").decode("utf-8", errors="replace").strip()}')
                break
            else:
                for info in json.loads(process.stdout):
                    ha = hash_part(info['path'])
                    one_todo = [
                        name
                        for name in [info['url'], f'{ha}.narinfo']
                        if name not in seen_paths
                    ]
                    seen_paths.update(one_todo)
                    if one_todo:
                        todo.append(one_todo)
        else:
            seen_paths.clear()
            logging.info(f'    - {len(todo)} paths to download')

            digits = len(str(len(todo)))

            def try_mirror(index, paths):
                index += 1
                prefix = f'[{str(index).rjust(digits)}/{len(todo)}]'
                try:
                    for path in paths:
                        url = f'{upstream_binary_cache}/{path}'
                        dest = working_dir / STORE_DIR / path
                        if dest.exists(): continue
                        download(url, dest)
                        logging.info(f'    - {prefix} {path}')
                    return True
                except (requests.exceptions.ConnectionError, WrongSize):
                    return False

            # Each slot takes the next path as soon as it finishes. One large
            # NAR must not stall an entire batch or queue a Future per path.
            pending = iter(enumerate(todo))
            pending_lock = threading.Lock()
            aborted = threading.Event()

            def drain():
                ok = True
                while not aborted.is_set():
                    with pending_lock:
                        job = next(pending, None)
                    if job is None:
                        break
                    try:
                        if not try_mirror(*job):
                            ok = False
                    except Exception:
                        aborted.set()
                        raise
                return ok

            with ThreadPoolExecutor(max_workers=THREADS) as executor:
                slots = [executor.submit(drain) for _ in range(min(THREADS, len(todo)))]
                for slot in slots:
                    if not slot.result():
                        channel_failure = True

        if removed_path:
            atomic_write_file(chan_path_update / '.upstream-unavailable.json',
                              json.dumps(dict(channel=channel, path=removed_path, source=upstream_binary_cache)))
            # This release cannot be published. Drop its pending alias so it does
            # not suspend retention/GC forever; leave the published release intact.
            chan_path_update.unlink()
            unavailable.append(channel)
            logging.warning(f'    - Skipped unavailable upstream release of {channel}; no new symlink published')
        elif channel_failure:
            failure = True
            logging.info(f'    - Finished with errors, not updating symlink')
        else:
            (chan_path_update / '.upstream-unavailable.json').unlink(missing_ok=True)
            (chan_path_update / '.sync-complete').touch()
            chan_path_update.rename(chan_path)
            logging.info(f'    - Finished with success, symlink updated')

    if unavailable and not failure:
        print('SYNORA_STATUS=success_with_warnings', flush=True)
        print('SYNORA_MESSAGE=Official cache removed paths; channel updates skipped, published versions retained: '+', '.join(unavailable), flush=True)

def parse_narinfo(narinfo):
    res = {}
    for line in narinfo.splitlines():
        key, value = line.split(': ', 1)
        res[key] = value
    return res

def garbage_collect():
    logging.info(f'- Collecting garbage')

    for directory in (RELEASES_DIR, STORE_DIR, f'{STORE_DIR}/nar'):
        (working_dir / directory).mkdir(parents=True, exist_ok=True)
    if any(working_dir.glob('.*.update')):
        logging.info('  - Retaining cache while interrupted channel downloads resume')
        return
    time_threshold = datetime.now(pytz.utc) - timedelta(days=RETAIN_DAYS)
    # Published channels remain usable even when upstream stops updating them.
    published = {p.resolve() for p in working_dir.iterdir()
                 if p.is_symlink() and not p.name.startswith('.')}
    completed = set()

    last_updated = {}
    latest = {}
    alive = set()

    for release in (working_dir / RELEASES_DIR).iterdir():
        # This release never finished downloading
        if not (release / '.sync-complete').exists() and release.resolve() not in published:
            continue
        completed.add(release)

        channel = release.name.split('@')[0]
        date_str = (release / '.released-time').read_text()
        date_match = re.match(r'\d+-\d+-\d+ \d+:\d+:\d+', date_str)
        assert date_match is not None, f'Release {release!r} has invalid time {date_str!r}'
        date_str = date_match[0]
        released_date = datetime.strptime(date_str, '%Y-%m-%d %H:%M:%S').replace(tzinfo=pytz.utc)

        if release.resolve() in published:
            alive.add(release)

        if released_date >= time_threshold:
            alive.add(release)

        if channel not in last_updated \
            or last_updated[channel] < released_date:
            last_updated[channel] = released_date
            latest[channel] = release

    alive.update(latest.values())

    logging.info(f'  - {len(alive)} releases alive')

    closure = set()

    for release in alive:
        with lzma.open(str(release / 'store-paths.xz')) as f:
            paths = [ path.rstrip() for path in f ]

        # Workaround to temporarily fix https://github.com/tuna/issues/issues/1855
        paths = [
            path
            for path in paths
            if b'texlive-2022-env-man' not in path
                and b'texlive-2022-env-info' not in path
        ]

        for process in path_info_batches(nix_store_dest, paths, json_output=False):
            if process.returncode != 0:
                detail = (process.stderr or b'').decode(errors='replace').strip()[-1000:]
                raise RuntimeError(f'Cannot calculate cache closure for {release}; refusing garbage collection: {detail}')
            result_paths = process.stdout.decode().splitlines()
            if not result_paths:
                raise RuntimeError(f'Empty cache closure for {release}; refusing garbage collection')
            for path in result_paths:
                closure.add(hash_part(path))

    logging.info(f'  - {len(closure)} narinfo files in closure')

    closure_nar = set()

    for hash in closure:
        narinfo_path = working_dir / STORE_DIR / f'{hash}.narinfo'
        narinfo = narinfo_path.read_text()
        narinfo = parse_narinfo(narinfo)
        closure_nar.add(narinfo['URL'])

    logging.info(f'  - {len(closure_nar)} nar files in closure')

    deleted_narinfo = 0
    deleted_nar = 0

    for path in (working_dir / STORE_DIR).iterdir():
        if not path.name.endswith('.narinfo'):
            continue

        hash = path.name.split('.narinfo', 1)[0]
        if hash in closure:
            continue

        deleted_narinfo += 1

        if DELETE_OLD:
            narinfo = parse_narinfo(path.read_text())
            try:
                path.unlink()
            except:
                pass

    for path in (working_dir / STORE_DIR / 'nar').iterdir():
        if f'nar/{path.name}' in closure_nar:
            continue

        deleted_nar += 1

        if DELETE_OLD:
            try:
                path.unlink()
            except:
                pass

    if DELETE_OLD:
        for release in completed - alive:
            shutil.rmtree(release)
        logging.info(f'  - {deleted_narinfo} narinfo files deleted')
        logging.info(f'  - {deleted_nar} nar files deleted')
    else:
        logging.info(f'  - {deleted_narinfo} narinfo files unreachable')
        logging.info(f'  - {deleted_nar} nar files unreachable')

if __name__ == '__main__':
    garbage_collect()
    channels = clone_channels()
    update_channels(channels)
    if failure:
        sys.exit(1)
