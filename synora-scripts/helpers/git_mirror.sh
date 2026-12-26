# Shared git-mirror helpers (tunasync git.sh behavior, without verbose
# ref listing or `find objects` walks that pin CPU and never look "done").
# shellcheck shell=bash

git_mirror_clean_pack_tmp() {
	local repo_dir="$1"
	local pack="$repo_dir/objects/pack"
	if [[ -d "$repo_dir/.git/objects/pack" ]]; then
		pack="$repo_dir/.git/objects/pack"
	fi
	if [[ ! -d "$pack" ]]; then
		return 0
	fi
	find "$pack" -maxdepth 1 -type f \( \
		-name 'tmp_pack_*' -o \
		-name 'tmp_idx_*' -o \
		-name 'tmp_obj_*' -o \
		-name 'tmp_bitmap_*' -o \
		-name '.tmp-*' \
	\) -delete 2>/dev/null || true
}

# Empty mirrors need a full history transfer; incremental fetches stay bounded
# to one hour. Native git jobs can override this in their repository config.
git_mirror_timeout() {
	local repo_dir="$1" duration
	duration=$(git -C "$repo_dir" config --get synora.syncTimeout 2>/dev/null || true)
	if [[ -z "$duration" ]]; then
		if git -C "$repo_dir" show-ref --quiet 2>/dev/null; then
			duration=1h
		else
			duration=6h
		fi
	fi
	if [[ "$duration" != unlimited && ! "$duration" =~ ^[1-9][0-9]*[smhd]?$ ]]; then
		echo "Invalid synora.syncTimeout: use a positive duration such as 6h or unlimited" >&2
		return 2
	fi
	printf '%s\n' "$duration"
}

git_mirror_transfer() {
	local duration="$1"
	shift
	if [[ "$duration" == unlimited ]]; then
		git "$@"
	else
		/usr/bin/timeout -s INT -k 30s "$duration" git "$@"
	fi
}

git_mirror_init() {
	local upstream="$1"
	local repo_dir="$2"
	local duration
	duration=$(git_mirror_timeout "$repo_dir") || return $?
	echo "Git initial clone timeout: $duration"
	git_mirror_transfer "$duration" clone --mirror "$upstream" "$repo_dir"
}

git_mirror_update() {
	local upstream="$1"
	local repo_dir="$2"
	cd "$repo_dir" || return 1
	git_mirror_clean_pack_tmp "$repo_dir"
	local seed
	seed=$(git config --get synora.bootstrapUrl || true)
	if [[ -n "$seed" ]] && ! git show-ref --quiet; then
		python3 "$(dirname -- "${BASH_SOURCE[0]}")/git_bootstrap.py" "$seed" "$repo_dir" || return $?
	fi
	echo "==== SYNC $repo_dir START ===="
	git remote set-url origin "$upstream"
	local ret=0 duration
	duration=$(git_mirror_timeout "$repo_dir") || return $?
	if [[ "$duration" == unlimited ]]; then
		echo "Git fetch timeout: unlimited"
	else
		echo "Git fetch timeout: $duration (INT, then KILL after 30s)"
	fi
	# A detached GC is killed on container exit and can leave packed-refs locked.
	git_mirror_transfer "$duration" -c gc.autoDetach=false -c maintenance.autoDetach=false remote update --prune || ret=$?
	if [[ "$ret" -ne 0 ]]; then
		echo "git update failed with rc=$ret"
		echo "==== SYNC $repo_dir FAILED ===="
		return "$ret"
	fi
	local head
	head=$(git remote show origin | awk '/HEAD branch:/ {print $NF}')
	if [[ -n "$head" && "$head" != "(unknown)" ]]; then
		echo "ref: refs/heads/$head" >HEAD
	fi
	local loose
	loose=$(git count-objects -v | awk '/^count:/{print $2}')
	loose=${loose:-0}
	echo "loose objects: $loose"
	if [[ "$loose" -gt 50 ]]; then
		echo "repacking loose objects..."
		git repack -a -b -d
	fi
	local packed extra
	packed=$(git count-objects -v | awk '/^size-pack:/{print $2}')
	extra=$(git count-objects -v | awk '/^size:/{print $2}')
	packed=${packed:-0}
	extra=${extra:-0}
	GIT_MIRROR_BYTES=$(( (packed + extra) * 1024 ))
	echo "==== SYNC $repo_dir DONE ===="
	return 0
}

git_loose_count() {
	git count-objects -v | awk '/^count:/{print $2}'
}
