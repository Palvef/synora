#!/bin/bash
set -e

REPO=${REPO:-"/usr/local/bin/repo"}
USE_BITMAP_INDEX=${USE_BITMAP_INDEX:-"0"}
UPSTREAM=${SYNORA_UPSTREAM:-"https://android.googlesource.com/mirror/manifest"}
AOSP_SYNC_JOBS=${AOSP_SYNC_JOBS:-"4"}

if [[ ! "$AOSP_SYNC_JOBS" =~ ^[1-9][0-9]*$ ]]; then
	echo "AOSP_SYNC_JOBS must be a positive integer" >&2
	exit 2
fi

git config --global user.email "mirrors@hernet"
git config --global user.name "hernet mirrors"

repo_sync_rc=0

function repo_init() {
	mkdir -p "$SYNORA_STORAGE"
	cd "$SYNORA_STORAGE"
	"$REPO" init -u "$UPSTREAM" --mirror
}

function repo_sync() {
	cd "$SYNORA_STORAGE"
	export SYNORA_AOSP_REAL_GIT="$(command -v git)"
	local helper_dir
	helper_dir=$(mktemp -d)
	ln -s "$(dirname "$(realpath "$0")")/helpers/aosp_git.py" "$helper_dir/git"
	set +e
	PATH="$helper_dir:$PATH" "$REPO" sync -v --prune -j"$AOSP_SYNC_JOBS"
	repo_sync_rc=$?
	rm -rf "$helper_dir"
	set -e
	if [[ "$repo_sync_rc" -ne 0 ]]; then
		echo "ERROR: AOSP repository synchronization failed (exit $repo_sync_rc)."
	fi
}

function git_repack() {
	echo "Start writing bitmap index"
	set -o pipefail
	# Stop at bare repositories so find does not walk the object databases
	# that du and Git already inspect. Preserve whitespace in project names.
	repos=$(mktemp)
	trap 'rm -f -- "$repos"' EXIT
	find "$SYNORA_STORAGE" -type d \( -name .repo -prune -o -name '*.git' -prune -print0 \) > "$repos"
	while IFS= read -r -d '' repo; do
		cd -- "$repo"
		size=$(du -sk . | cut -f1)
		total_size=$((total_size + 1024 * size))
		loose=$(git count-objects -v | awk '/^count:/{print $2}')
		if [[ "${loose:-0}" -gt 50 && "$size" -gt "100000" ]]; then
			# The delta search window is allocated per packing thread.
			git repack -a -b -d --threads=2 --window-memory=128m
		fi
	done < "$repos"
}

if [[ ! -d "$SYNORA_STORAGE/git-repo.git" ]]; then
	echo "Initializing AOSP mirror"
	repo_init
fi

repo_sync
if [[ "$repo_sync_rc" -ne 0 ]]; then
	exit "$repo_sync_rc"
fi

total_size=0
if [[ "$USE_BITMAP_INDEX" == "1" ]]; then
	git_repack
	echo "Total size is" $(numfmt --to=iec $total_size)
fi
exit $repo_sync_rc
