#!/usr/bin/env python3
import argparse
import bz2
import gzip
import hashlib
import logging
import lzma
import math
import os
import re
import shutil
import sys
import socket
import stat
import time
import traceback
from email.utils import parsedate_to_datetime
from pathlib import Path
from typing import Dict, List, Tuple

import requests

_HELPERS = Path(__file__).resolve().parent / "helpers"
if str(_HELPERS) not in sys.path:
    sys.path.insert(0, str(_HELPERS))
try:
    import http_connect
    http_connect.enable()
except Exception:
    pass

logger = logging.getLogger(__name__)
logger.setLevel(logging.INFO)
handler = logging.StreamHandler()
formatter = logging.Formatter(
    "%(asctime)s.%(msecs)03d - %(filename)s:%(lineno)d [%(levelname)s] %(message)s",
    datefmt="%Y-%m-%dT%H:%M:%S",
)
handler.setFormatter(formatter)
if not logger.handlers:
    logger.addHandler(handler)
logger.propagate = False

APT_SYNC_USER_AGENT = os.getenv("APT_SYNC_USER_AGENT", "APT-Mirror-Tool/1.0")
requests.utils.default_user_agent = lambda: APT_SYNC_USER_AGENT

# set preferred address family
import requests.packages.urllib3.util.connection as urllib3_cn

USE_ADDR_FAMILY = os.getenv("USE_ADDR_FAMILY", "").strip().lower()
if USE_ADDR_FAMILY != "":
    assert USE_ADDR_FAMILY in [
        "ipv4",
        "ipv6",
    ], "USE_ADDR_FAMILY must be either ipv4 or ipv6"
    urllib3_cn.allowed_gai_family = lambda: (
        socket.AF_INET if USE_ADDR_FAMILY == "ipv4" else socket.AF_INET6
    )

from repo_discovery import apt_suites, release_fields
ARCH_NO_PKGIDX = ["dep11", "i18n", "cnf", "neon"]
MAX_RETRY = int(os.getenv("MAX_RETRY", "3"))
DOWNLOAD_TIMEOUT = int(os.getenv("DOWNLOAD_TIMEOUT", "1800"))
REPO_SIZE_FILE = os.getenv("REPO_SIZE_FILE", "")

pattern_os_template = re.compile(r"@\{(.+)\}")
pattern_package_name = re.compile(r"^Filename: (.+)$", re.MULTILINE)
pattern_package_size = re.compile(r"^Size: (\d+)$", re.MULTILINE)
pattern_package_sha256 = re.compile(r"^SHA256: (\w{64})$", re.MULTILINE)
pattern_package = re.compile(r"^Package: (.+)$", re.MULTILINE)
pattern_section = re.compile(r"^Section: (.+)$", re.MULTILINE)
download_cache = dict()
last_request_started = None


def check_args(prop: str, lst: List[str]):
    for s in lst:
        if len(s) == 0 or " " in s:
            raise ValueError(f"Invalid item in {prop}: {repr(s)}")



def check_and_download(url: str, dst_file: Path, caching=False) -> int:
    global last_request_started
    try:
        interval = float(os.getenv('APT_REQUEST_INTERVAL', '0'))
        if not math.isfinite(interval) or not 0 <= interval <= 60:
            raise ValueError('APT_REQUEST_INTERVAL must be between 0 and 60 seconds')
        if caching:
            if url in download_cache:
                logger.info(f"Using cached content: {url}")
                with dst_file.open("wb") as f:
                    f.write(download_cache[url])
                return 0
            cached = bytearray()
        if interval:
            now = time.monotonic()
            if last_request_started is not None:
                delay = last_request_started + interval - now
                if delay > 0:
                    time.sleep(delay)
            last_request_started = time.monotonic()
        start = time.time()
        with requests.get(url, stream=True, timeout=(30, 60)) as r:
            r.raise_for_status()
            if "last-modified" in r.headers:
                remote_ts = parsedate_to_datetime(
                    r.headers["last-modified"]
                ).timestamp()
            else:
                remote_ts = None

            with dst_file.open("wb") as f:
                for chunk in r.iter_content(chunk_size=1024**2):
                    if time.time() - start > DOWNLOAD_TIMEOUT:
                        raise TimeoutError("Download timeout")
                    if not chunk:
                        continue  # filter out keep-alive new chunks

                    f.write(chunk)
                    if caching:
                        cached.extend(chunk)
            if caching:
                download_cache[url] = cached
            if remote_ts is not None:
                os.utime(dst_file, (remote_ts, remote_ts))
        return 0
    except BaseException as e:
        logger.error(f"Error occurred: {e}")
        if dst_file.is_file():
            dst_file.unlink()
        if url in download_cache:
            del download_cache[url]
    return 1


def mkdir_with_dot_tmp(folder: Path) -> Tuple[Path, Path]:
    tmpdir = folder / ".tmp"
    if tmpdir.is_dir():
        shutil.rmtree(str(tmpdir))
    tmpdir.mkdir(parents=True, exist_ok=True)
    return (folder, tmpdir)


def move_files_in(src: Path, dst: Path):
    empty = True
    for file in src.glob("*"):
        empty = False
        logger.info(f"moving {file} to {dst}")
        # shutil.move(str(file), str(dst))
        if file.is_dir():
            (dst / file.name).mkdir(parents=True, exist_ok=True)
            move_files_in(file, dst / file.name)
            file.rmdir()  # rmdir wont fail as all files in it have been moved
        else:
            file.rename(dst / file.name)  # Overwrite files
    if empty:
        logger.info(f"{src} is empty")


INDEX_OPENERS = {"": open, ".xz": lzma.open, ".gz": gzip.open, ".bz2": bz2.open}


def package_records(path):
    """Stream Debian control stanzas, including one without a final blank line."""
    pending = ""
    with INDEX_OPENERS[path.suffix](path, "rt", encoding="utf-8") as stream:
        while chunk := stream.read(256 * 1024):
            records = (pending + chunk).split("\n\n")
            pending = records.pop()
            yield from records
        if pending:
            yield pending.rstrip("\n")


def safe_relative(name):
    return name not in ("", ".") and not name.startswith("/") and ".." not in name.split("/")


def apt_mirror(
    base_url: str,
    dist: str,
    repo: str,
    arch: str,
    dest_base_dir: Path,
    deb_set: Dict[str, int],
) -> int:
    if not dest_base_dir.is_dir():
        logger.error("Destination directory is empty, cannot continue")
        return 1
    logger.info(f"Started mirroring {base_url} {dist}, {repo}, {arch}!")

    # download Release files
    dist_dir, dist_tmp_dir = mkdir_with_dot_tmp(dest_base_dir / "dists" / dist)
    check_and_download(
        f"{base_url}/dists/{dist}/InRelease", dist_tmp_dir / "InRelease", caching=True
    )
    if (
        check_and_download(
            f"{base_url}/dists/{dist}/Release", dist_tmp_dir / "Release", caching=True
        )
        != 0
    ):
        logger.error("Invalid Repository")
        if not (dist_dir / "Release").is_file():
            logger.warning(
                f"{dist_dir/'Release'} never existed, upstream may not provide packages for {dist}, ignore this error"
            )
            return 0
        return 1
    check_and_download(
        f"{base_url}/dists/{dist}/Release.gpg",
        dist_tmp_dir / "Release.gpg",
        caching=True,
    )

    comp_dir, comp_tmp_dir = mkdir_with_dot_tmp(dist_dir / repo)

    # load Package Index URLs from the Release file
    release_file = dist_tmp_dir / "Release"
    arch_dir = arch if arch in ARCH_NO_PKGIDX else f"binary-{arch}"
    pkgidx_dir, pkgidx_tmp_dir = mkdir_with_dot_tmp(comp_dir / arch_dir)
    with open(release_file, "r") as fd:
        package_index = None
        cnt_start = False
        listed_pkgidx = False
        for line in fd:
            if cnt_start:
                fields = line.split()
                if (
                    len(fields) != 3 or len(fields[0]) != 64
                ):  # 64 is SHA-256 checksum length
                    break
                checksum, filesize, filename = tuple(fields)
                if (
                    filename.startswith(f"{repo}/{arch_dir}/")
                    or filename.startswith(f"{repo}/Contents-{arch}")
                    or filename.startswith(f"Contents-{arch}")
                ):
                    if Path(filename).stem == "Packages":
                        listed_pkgidx = True
                    fn = Path(filename)
                    if not safe_relative(filename):
                        logger.error("Unsafe index path: %s", filename)
                        return 1
                    if len(fn.parts) <= 3:
                        # Contents-amd64.gz
                        # main/Contents-amd64.gz
                        # main/binary-all/Packages
                        pkgidx_file = dist_dir / fn.parent / ".tmp" / fn.name
                    else:
                        # main/dep11/by-hash/MD5Sum/0af5c69679a24671cfd7579095a9cb5e
                        # deep_tmp_dir is in pkgidx_tmp_dir hence no extra garbage collection needed
                        deep_tmp_dir = (
                            dist_dir
                            / Path(fn.parts[0])
                            / Path(fn.parts[1])
                            / ".tmp"
                            / Path("/".join(fn.parts[2:-1]))
                        )
                        deep_tmp_dir.mkdir(parents=True, exist_ok=True)
                        pkgidx_file = deep_tmp_dir / fn.name
                else:
                    logger.debug("Ignoring index outside selection: %s", filename)
                    continue
                pkglist_url = f"{base_url}/dists/{dist}/{filename}"
                if check_and_download(pkglist_url, pkgidx_file) != 0:
                    logger.error(f"Failed to download: {pkglist_url}")
                    continue

                if pkgidx_file.stat().st_size != int(filesize):
                    logger.error(f"Invalid size of {pkgidx_file}, expected {filesize}, skipped")
                    pkgidx_file.unlink()
                    continue
                with pkgidx_file.open("rb") as t:
                    digest = hashlib.file_digest(t, "sha256").hexdigest()
                if digest != checksum:
                    logger.error(f"Invalid checksum of {pkgidx_file}, expected {checksum}, skipped")
                    pkgidx_file.unlink()
                    continue
                if package_index is None and pkgidx_file.stem == "Packages" and pkgidx_file.suffix in INDEX_OPENERS:
                    package_index = pkgidx_file

            # Currently only support SHA-256 checksum, because
            # "Clients may not use the MD5Sum and SHA1 fields for security purposes, and must require a SHA256 or a SHA512 field."
            # from https://wiki.debian.org/DebianRepository/Format#A.22Release.22_files
            if line.startswith("SHA256:"):
                cnt_start = True
    if not cnt_start:
        logger.error("Cannot find SHA-256 checksum")
        return 1

    def collect_tmp_dir():
        try:
            move_files_in(pkgidx_tmp_dir, pkgidx_dir)
            move_files_in(comp_tmp_dir, comp_dir)
            move_files_in(dist_tmp_dir, dist_dir)

            pkgidx_tmp_dir.rmdir()
            comp_tmp_dir.rmdir()
            dist_tmp_dir.rmdir()
            return 0
        except:
            traceback.print_exc()
            return 1

    if arch in ARCH_NO_PKGIDX:
        if collect_tmp_dir() == 1:
            return 1
        logger.info(f"Mirroring {base_url} {dist}, {repo}, {arch} done!")
        return 0

    if package_index is None:
        if not listed_pkgidx:
            logger.warning(
                f"upstream does not provide {dist}/{repo}/{arch}, skip"
            )
            return 0
        logger.error("index is empty, failed")
        if len(list(pkgidx_dir.glob("Packages*"))) == 0:
            logger.warning(
                f"{pkgidx_dir/'Packages'} never existed, upstream may not provide {dist}/{repo}/{arch}, ignore this error"
            )
            return 0
        return 1

    # Download packages
    err = 0
    deb_count = 0
    deb_size = 0
    for pkg in package_records(package_index):
        if len(pkg) < 10:  # ignore blanks
            continue
        try:
            pkg_filename = pattern_package_name.search(pkg).group(1)
            pkg_size = int(pattern_package_size.search(pkg).group(1))
            pkg_checksum = pattern_package_sha256.search(pkg).group(1)
        except:
            logger.error("Failed to parse one package description")
            traceback.print_exc()
            err = 1
            continue
        if not safe_relative(pkg_filename):
            logger.error("Unsafe package path: %s", pkg_filename)
            return 1
        if excluded_file(pkg_filename):
            logger.info('Filtered debug/test package: %s', pkg_filename)
            continue
        package_name = pattern_package.search(pkg)
        section = pattern_section.search(pkg)
        if excluded(package_name.group(1) if package_name else Path(pkg_filename).name.split('_')[0], section.group(1) if section else ''):
            logger.info('Filtered debug/test package: %s', pkg_filename)
            continue
        deb_count += 1
        deb_size += pkg_size

        dest_filename = dest_base_dir / pkg_filename
        dest_dir = dest_filename.parent
        if not dest_dir.is_dir():
            dest_dir.mkdir(parents=True, exist_ok=True)
        if dest_filename.suffix in (".deb", ".udeb", ".ddeb"):
            deb_set[str(dest_filename.relative_to(dest_base_dir))] = pkg_size
        try:
            local = dest_filename.stat()
        except FileNotFoundError:
            local = None
        if local and stat.S_ISREG(local.st_mode) and local.st_size == pkg_size:
            logger.debug("Skipping %s, size %d", pkg_filename, pkg_size)
            continue

        pkg_url = f"{base_url}/{pkg_filename}"
        dest_tmp_filename = dest_filename.with_name("._syncing_." + dest_filename.name)
        for retry in range(MAX_RETRY):
            logger.info(f"downloading {pkg_url} to {dest_filename}")
            if check_and_download(pkg_url, dest_tmp_filename) != 0:
                continue

            sha = hashlib.sha256()
            with dest_tmp_filename.open("rb") as f:
                for block in iter(lambda: f.read(1024**2), b""):
                    sha.update(block)
            if sha.hexdigest() != pkg_checksum:
                logger.error(f"Invalid checksum of {dest_filename}, expected {pkg_checksum}")
                dest_tmp_filename.unlink()
                continue
            dest_tmp_filename.rename(dest_filename)
            break
        else:
            logger.error(f"Failed to download {dest_filename}")
            err = 1

    if err or collect_tmp_dir() == 1:
        return 1
    logger.info(f"Mirroring {base_url} {dist}, {repo}, {arch} done!")
    logger.info(f"{deb_count} packages, {deb_size} bytes in total")
    return err


def apt_delete_old_debs(dest_base_dir: Path, remote_set: Dict[str, int], dry_run: bool):
    on_disk = set(
        [str(i.relative_to(dest_base_dir)) for extension in ("deb", "udeb", "ddeb") for i in dest_base_dir.glob("**/*."+extension)]
    )
    deleting = on_disk - remote_set.keys()
    # print(on_disk)
    # print(remote_set)
    logger.info(f"Deleting {len(deleting)} packages not in the index{' (dry run)' if dry_run else ''}")
    for i in deleting:
        if dry_run:
            logger.info(f"Will delete {i}")
        else:
            logger.info(f"Deleting {i}")
            (dest_base_dir / i).unlink()


def retained_apt_suites(root, selected, base_url, remove_missing=False):
    retained = set()
    dists = root / 'dists'
    for release in dists.rglob('Release'):
        if '.tmp' in release.parts or release.is_symlink():
            continue
        # Component/binary Release files are not suites and must not disable GC.
        fields = dict(line.split(':', 1) for line in release.read_text(errors='replace').splitlines() if ':' in line and not line.startswith(' '))
        if 'Components' not in fields or 'Architectures' not in fields:
            continue
        suite = str(release.parent.relative_to(dists))
        if suite in selected:
            continue
        if remove_missing and not any(s.startswith(suite+'/') for s in selected):
            statuses = []
            for filename in ('Release', 'InRelease'):
                response = requests.get(base_url.rstrip('/')+'/dists/'+suite+'/'+filename, stream=True, timeout=(30,60))
                try:
                    statuses.append(response.status_code)
                    if response.status_code not in (404,410): response.raise_for_status()
                finally:
                    response.close()
            if all(code in (404,410) for code in statuses):
                if not release.parent.resolve().is_relative_to(dists.resolve()):
                    raise RuntimeError('APT cleanup path escapes repository')
                logger.info('Removing retired upstream suite %s', suite)
                shutil.rmtree(release.parent)
                continue
        retained.add(suite)
    return retained


from repo_selection import Selection
from package_policy import excluded, excluded_file, prune_excluded

def main():

    parser = argparse.ArgumentParser()
    parser.add_argument("base_url", type=str, help="base URL")
    parser.add_argument("os_version", type=str, help="e.g. buster,@ubuntu-lts")
    parser.add_argument("component", type=str, help="e.g. multiverse,contrib")
    parser.add_argument("arch", type=str, help="e.g. i386,amd64")
    parser.add_argument("working_dir", type=Path, help="working directory")
    parser.add_argument(
        "--delete", action="store_true", help="delete unreferenced package files"
    )
    parser.add_argument(
        "--delete-dry-run",
        action="store_true",
        help="print package files to be deleted only",
    )
    parser.add_argument("--dry-run", action="store_true", help="discover and validate metadata without writing packages")
    args = parser.parse_args()
    selection = Selection('APT', args.base_url)

    # generate lists of os codenames
    os_list = args.os_version.split(",")
    check_args("os_version", os_list)
    os_list = apt_suites(args.base_url, args.os_version)

    # generate a list of components and archs for each os codename
    def generate_list_for_oses(raw: str, name: str) -> List[List[str]]:
        n_os = len(os_list)
        if ":" in raw:
            # specify os codenames for each component
            lists = []
            for l in raw.split(":"):
                list_for_os = l.split(",")
                check_args(name, list_for_os)
                lists.append(list_for_os)
            assert len(lists) == n_os, f"{name} must be specified for each component"
        else:
            # use same os codenames for all components
            l = raw.split(",")
            check_args(name, l)
            lists = [l] * n_os
        return lists

    component_lists = generate_list_for_oses(args.component, "component")
    arch_lists = generate_list_for_oses(selection.architectures or args.arch, "arch")

    # Discover metadata before creating directories or deleting any old package.
    for i, suite in enumerate(os_list):
        if not selection.matches('VERSIONS', suite):
            logger.info('Selection: version=%s sync=no', suite)
            continue
        if '@auto' in component_lists[i] or '@auto' in arch_lists[i]:
            fields = release_fields(args.base_url, suite)
            if '@auto' in component_lists[i]: component_lists[i] = fields['Components'].split()
            if '@auto' in arch_lists[i]: arch_lists[i] = fields['Architectures'].split()
    logger.info(f"Configuration: {os_list=}, {component_lists=}, {arch_lists=}")

    selected = []
    for suite, arches, components in zip(os_list, arch_lists, component_lists):
        for component in components:
            for arch in arches:
                enabled = selection.allows(suite, arch, component)
                logger.info('Selection: version=%s architecture=%s component=%s sync=%s', suite, arch, component, 'yes' if enabled else 'no')
                if enabled: selected.append((suite, component, arch))
    if args.dry_run or not selected:
        if not selected: logger.info('No repositories selected; keeping existing content')
        return
    args.working_dir.mkdir(parents=True, exist_ok=True)
    failed = []
    deb_set = {}

    for os, comp, arch in selected:
        if apt_mirror(args.base_url, os, comp, arch, args.working_dir, deb_set=deb_set) != 0:
            failed.append((os, comp, arch))
    if len(failed) > 0:
        logger.error(f"Failed APT repos of {args.base_url}: {failed}")
        sys.exit(1)
    if not args.delete_dry_run:
        logger.info('Removed %d excluded debug/test packages', prune_excluded(args.working_dir))
    retained_suites = retained_apt_suites(args.working_dir, set(os_list), args.base_url, args.delete and not selection.active)
    if selection.active and (args.delete or args.delete_dry_run):
        logger.info("Selection filters active; skipping deletion to retain excluded content")
    elif retained_suites and (args.delete or args.delete_dry_run):
        logger.warning('Keeping packages for suites outside this run: %s; skipping deletion', sorted(retained_suites))
    elif args.delete or args.delete_dry_run:
        apt_delete_old_debs(args.working_dir, deb_set, args.delete_dry_run)

    if len(REPO_SIZE_FILE) > 0:
        with open(REPO_SIZE_FILE, "a") as fd:
            total_size = sum(deb_set.values())
            fd.write(f"+{total_size}")


if __name__ == "__main__":
    main()
