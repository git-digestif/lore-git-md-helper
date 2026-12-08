#!/bin/bash

# Add the new emails of the lore archive of the Git mailing list to the
# lore-git-md corpus, then summarize them and write the digests, as the
# retired "Daily digest" GitHub workflow did.
#
# Usage: daily-digest.sh [--debug] [--once | --check | --status |
#                         --register-task | --start-in-tmux]
#
# Without an option, the script runs one cycle after the other, forever; a
# cycle starts at least an hour after the previous one did.  --once runs a
# single cycle.  --check tries what a cycle needs (the endpoint, the helper,
# both origins, a push, the model) and says what does not work, so that a
# problem shows before a cycle runs into it; it changes nothing but
# downloads the helper if it is not here yet.  --status shows whether a cycle
# is running, how the cycles ended last, and what the corpus has that is not
# pushed yet, and changes nothing.  --start-in-tmux runs the script in a new
# window of the tmux session, unless it runs in one already.  --register-task
# registers a Windows scheduled task that does that every hour.  --debug,
# which comes first, traces what the script does (the endpoint is left out)
# and has digestive keep the prompts and answers of its daily digests, and
# the drafts, audits and repairs of its weekly and monthly ones, in trace/ of
# the work directory.
#
# LORE_GIT_MD_WORK_DIR names the work directory (default: the current
# directory), which is created if missing and which the script changes into.
# It holds the bare repositories lore-git.git, a mirror of
# https://lore.kernel.org/git/1, and lore-git-md.git, the corpus, which are
# cloned if missing, and helper/, the executables of the latest release of
# lore-git-md-helper.  The endpoint of Azure OpenAI must be in
# AZURE_OPENAI_ENDPOINT or, if that is unset or empty, on the first line of
# ~/.lore-git-md-endpoint, and `az login` must have been run: the Azure access
# tokens come from the Azure CLI, not from an API key.  Nothing waits for a
# person to answer: Git and the Git Credential Manager fail instead of
# asking for a credential.  Only one cycle runs at a time: the directory
# daily-digest.lock of the work directory is the lock.  Every cycle is logged in
# daily-digest.log of the work directory, with the time in UTC before each line;
# the log is moved aside when it grows past 10 MB.  What a cycle prints, on the
# terminal and in the log, has the endpoint replaced by <endpoint>.

set -eu

# --debug has to come first; the usage above says what it does.
debug=
if test "${1-}" = --debug
then
	debug=1
	shift
fi

# $0 may be relative, so this has to come before changing the directory.
script=$(cd "$(dirname "$0")" && pwd)/${0##*/}
work_dir=${LORE_GIT_MD_WORK_DIR:-.}
# --status only looks, so it does not create the work directory.
test "${1-}" = --status || mkdir -p "$work_dir"
cd "$work_dir"
work_dir=$PWD
# Relative names: update-lore-git-md puts the name of the archive into the
# subject of its import commits, and the corpus is public.
source_repo=lore-git.git
target_repo=lore-git-md.git
source_url=https://lore.kernel.org/git/1
target_url=https://github.com/git-digestif/lore-git-md.git
task_name=lore-git-md-daily-digest
window_name=daily-digest
lock_dir=$work_dir/daily-digest.lock
log_file=$work_dir/daily-digest.log
# The log is moved aside, replacing the one before it, when it grows past this
# many bytes.
log_limit=10000000

# Nobody is there to answer a prompt when this runs from a scheduled task or a
# tmux window, and a credential dialog that nobody sees stalls the cycle at its
# first push.  So Git and the Git Credential Manager give up instead of asking.
export GIT_TERMINAL_PROMPT=0 GCM_INTERACTIVE=false GIT_ASKPASS=false

die () {
	echo "$*" >&2
	exit 1
}

target_git () {
	git --git-dir="$target_repo" "$@"
}

# Copy what comes in on the standard input to the standard output and, with the
# time in UTC in front of every line, to the log.  The endpoint of Azure OpenAI
# is replaced by <endpoint> in both, as an error message may quote it.
log_lines () {
	# Tracing this would show every line, endpoint included, again and again.
	{ set +x; } 2>/dev/null
	export TZ=UTC0
	while IFS= read -r line || test -n "$line"
	do
		test -z "${AZURE_OPENAI_ENDPOINT-}" ||
			line=${line//"$AZURE_OPENAI_ENDPOINT"/<endpoint>}
		printf '%s\n' "$line"
		printf '%(%Y-%m-%dT%H:%M:%SZ)T %s\n' -1 "$line" >>"$log_file"
		line=
	done
}

# Say it on the standard error and in the log.
say () {
	printf '%s\n' "$*" | log_lines >&2
}

# Let only one cycle run at a time: two would fight over the repositories and
# pay for the same model requests twice.  The lock is a directory holding the
# process ID of its owner.  The lock of a process that is gone (a reboot, a
# kill) is taken over, and so is one that is older than any cycle can take.
take_lock () {
	if ! mkdir "$lock_dir" 2>/dev/null
	then
		owner=$(cat "$lock_dir/pid" 2>/dev/null || :)
		if test -n "$owner" && kill -0 "$owner" 2>/dev/null &&
			test -z "$(find "$lock_dir" -maxdepth 0 -mmin +360)"
		then
			say "Another cycle is running: process $owner holds $lock_dir"
			exit 1
		fi
		say "Taking over the stale lock $lock_dir"
		rm -rf "$lock_dir"
		mkdir "$lock_dir" || die "Could not take the lock $lock_dir"
	fi
	echo $$ >"$lock_dir/pid"
	trap 'rm -rf "$lock_dir"' EXIT
}

# Unless AZURE_OPENAI_ENDPOINT is non-empty, take it from the first line of
# ~/.lore-git-md-endpoint: a scheduled task or a tmux window does not get the
# variables of the shell that started it.  A file written on Windows may start
# with a UTF-8 byte order mark and end in CR LF, or in no line ending at all.
take_endpoint () {
	test -z "${AZURE_OPENAI_ENDPOINT-}" || return 0
	endpoint_file=$HOME/.lore-git-md-endpoint
	test -f "$endpoint_file" || return 0
	AZURE_OPENAI_ENDPOINT=
	read -r AZURE_OPENAI_ENDPOINT <"$endpoint_file" || :
	AZURE_OPENAI_ENDPOINT=${AZURE_OPENAI_ENDPOINT#$'\xef\xbb\xbf'}
	AZURE_OPENAI_ENDPOINT=${AZURE_OPENAI_ENDPOINT%$'\r'}
	test -n "$AZURE_OPENAI_ENDPOINT" ||
		die "No endpoint on the first line of $endpoint_file"
	export AZURE_OPENAI_ENDPOINT
}

# Not even --debug shows the endpoint.
read_endpoint () {
	{ set +x; } 2>/dev/null
	take_endpoint
	test -z "$debug" || set -x
}

# Clone the repositories that do not exist yet.  The archive comes with all
# its contents, because update-lore-git-md reads every new email from it; the
# corpus comes without the contents of its files, which digestive fetches as
# it needs them.  Neither clone is shallow.
clone_repos () {
	test -d "$source_repo" ||
		git clone --bare "$source_url" "$source_repo"
	test -d "$target_repo" ||
		git clone --bare --filter=blob:none --single-branch \
			--branch main "$target_url" "$target_repo"
}

# Put the executables of the latest release of the helper for this system on
# the PATH, downloading them first if they are not in the cache yet.
install_helper () {
	case "$(uname -s)" in
	Linux) os=linux ext=tar.gz ;;
	MINGW* | MSYS* | CYGWIN*) os=windows ext=zip ;;
	*) die "Unsupported operating system: $(uname -s)" ;;
	esac
	arch=$(uname -m)
	# The bash of the Git SDK for ARM64 is an x64 build that runs
	# emulated, so uname -m says x86_64 there.  The CPU decides.
	case $os,${PROCESSOR_IDENTIFIER-} in
	windows,ARM*) arch=aarch64 ;;
	esac
	case $os-$arch in
	linux-x86_64 | windows-x86_64 | windows-aarch64) ;;
	*) die "No release of the helper for $os-$arch" ;;
	esac

	repo=git-digestif/lore-git-md-helper
	# The redirect of the latest release page names the tag.  The REST API
	# allows only 60 requests an hour per IP address without a token.
	tag=$(curl -fsSLI -o /dev/null -w '%{url_effective}' \
		"https://github.com/$repo/releases/latest" || :)
	case $tag in
	*/releases/tag/*) tag=${tag##*/} ;;
	*) die "Could not find the latest release of $repo" ;;
	esac

	name=lore-git-md-helper-$tag-$os-$arch
	url=https://github.com/$repo/releases/download/$tag/$name.$ext
	cache_dir=$work_dir/helper
	if ! test -d "$cache_dir/$name"
	then
		echo "Downloading $name" >&2
		mkdir -p "$cache_dir"
		tmp=$(mktemp -d "$cache_dir/tmp.XXXXXX")
		(
			trap 'rm -rf "$tmp"' EXIT
			curl -fsSL -o "$tmp/$name.$ext" "$url"
			case $ext in
			zip) unzip -q "$tmp/$name.$ext" -d "$tmp" ;;
			*) tar xzf "$tmp/$name.$ext" -C "$tmp" ;;
			esac
			mv "$tmp/$name" "$cache_dir/$name"
		)
	fi
	PATH=$cache_dir/$name:$PATH
}

# Fast-forward both repositories to their origins.  A corpus ref that is
# ahead of its origin is kept, and one that has diverged from it is an error.
fetch_repos () {
	git --git-dir="$source_repo" fetch origin master:master

	target_git fetch origin \
		+refs/heads/main:refs/remotes/origin/main \
		+refs/notes/msgid:refs/remotes/origin/notes/msgid
	for pair in refs/heads/main:refs/remotes/origin/main \
		refs/notes/msgid:refs/remotes/origin/notes/msgid
	do
		ref=${pair%%:*} tracking=${pair#*:}
		if ! target_git rev-parse -q --verify "$ref" >/dev/null ||
			target_git merge-base --is-ancestor "$ref" "$tracking"
		then
			target_git update-ref "$ref" "$tracking"
		elif ! target_git merge-base --is-ancestor "$tracking" "$ref"
		then
			die "$ref has diverged from $tracking"
		fi
	done
}

# Push both refs at once: update-lore-git-md insists that they carry the same
# Source-Commit trailer.  A bare clone has no fetch refspec, so the push does
# not move the tracking ref that --status counts the unpushed commits from.
push_corpus () {
	target_git push --atomic origin refs/heads/main refs/notes/msgid
	target_git update-ref refs/remotes/origin/main refs/heads/main
}

# Run the script in a new window of the tmux session, unless a window of that
# name has a live pane.  The window gets the environment of the tmux server,
# not this script's (except for PATH), so the work directory is passed on.
start_in_tmux () {
	tmux has-session 2>/dev/null || die "There is no tmux session"
	if tmux list-panes -a -F '#{window_name} #{pane_dead}' |
		grep -qx "$window_name 0"
	then
		echo "Already running in the tmux window $window_name" >&2
		return
	fi
	tmux new-window -d -n "$window_name" -c "$work_dir" "$(printf '%q ' \
		env "LORE_GIT_MD_WORK_DIR=$work_dir" "$BASH" "$script" \
		${debug:+--debug})"
}

# Register a Windows scheduled task that runs this script with
# --start-in-tmux a minute from now and every hour after that, also after the
# computer was asleep.
# CHERE_INVOKING keeps the login shell in the task's working directory.
# A task starts with the environment of the user, not that of this shell, so
# the HOME and MSYSTEM of this shell, if it has them, are passed on.  Without
# MSYSTEM, the login shell picks the MSYS flavor, whose Git may not find the
# credential helper that the other flavors have.
register_task () {
	case "$(uname -s)" in
	MINGW* | MSYS* | CYGWIN*) ;;
	*) die "--register-task works only on Windows" ;;
	esac

	env_exe=$(cygpath -w /usr/bin/env.exe)
	bash_exe=$(cygpath -w /usr/bin/bash.exe)
	win_dir=$(cygpath -w "$work_dir")
	args="CHERE_INVOKING=1 \"$bash_exe\" -l \"$script\" --start-in-tmux"
	test -z "${HOME-}" || args="HOME=\"$HOME\" $args"
	test -z "${MSYSTEM-}" || args="MSYSTEM=\"$MSYSTEM\" $args"

	ps=$(cat <<-\EOF
		$ErrorActionPreference = 'Stop'
		$action = New-ScheduledTaskAction -Execute $env:TASK_EXE `
		    -Argument $env:TASK_ARGS -WorkingDirectory $env:TASK_DIR
		$trigger = New-ScheduledTaskTrigger -Once `
		    -At (Get-Date).AddMinutes(1) `
		    -RepetitionInterval (New-TimeSpan -Hours 1)
		$settings = New-ScheduledTaskSettingsSet -StartWhenAvailable `
		    -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
		$null = Register-ScheduledTask -TaskName $env:TASK_NAME `
		    -Action $action -Trigger $trigger -Settings $settings -Force
	EOF
	)
	TASK_NAME=$task_name TASK_EXE=$env_exe \
	TASK_ARGS=$args TASK_DIR=$win_dir \
	powershell.exe -NoProfile -NonInteractive -Command "$ps"
	echo "Registered the scheduled task $task_name"
}

cycle () {
	clone_repos
	install_helper
	fetch_repos

	update-lore-git-md "$source_repo" "$target_repo"

	# update-lore-git-md has just checked that the two refs agree, so what
	# an interrupted cycle left behind can go out now, not only after
	# digestive, which may be interrupted in turn.
	push_corpus

	# Once the time limit is reached, digestive stops summarizing emails and
	# the next cycle resumes from what was committed, which is pushed even
	# if digestive failed.
	status=0
	digestive --azure-openai --azure-cli-token --since 2025/01/01 \
		--max-runtime 50m --target-repo "$target_repo" || status=$?

	push_corpus
	return $status
}

# Run one cycle.  What it prints goes to the terminal and, with the time in
# front of every line, to the log, which also says when the cycle started and
# how it ended.
run_once () {
	take_lock
	# 2>/dev/null comes first: the shell reports a failing < before it applies.
	test "$(wc -c 2>/dev/null <"$log_file" || echo 0)" -lt $log_limit ||
		mv -f "$log_file" "$log_file.1"
	say "Cycle started (process $$)"
	# Read here, not in the cycle, so that its output can leave it out.
	if ! err=$(read_endpoint 2>&1)
	then
		say "$err"
		say "Cycle finished with status 1"
		return 1
	fi
	read_endpoint
	{ cycle; } 2>&1 | log_lines
	status=${PIPESTATUS[0]}
	say "Cycle finished with status $status"
	return $status
}

# Show what the cycles are doing and have done, without changing anything.
show_status () {
	echo "Work directory: $work_dir"
	owner=$(cat "$lock_dir/pid" 2>/dev/null || :)
	if test -n "$owner" && kill -0 "$owner" 2>/dev/null
	then
		echo "A cycle is running: process $owner, since" \
			"$(date -u -r "$lock_dir" +%Y-%m-%dT%H:%M:%SZ)"
	else
		echo "No cycle is running"
	fi
	if test -d "$target_repo"
	then
		unpushed=$(target_git rev-list --count \
			refs/remotes/origin/main..refs/heads/main 2>/dev/null ||
			echo unknown)
		echo "Commits of the corpus that are not pushed: $unpushed"
		echo "The newest commits of the corpus:"
		target_git log -3 --format='  %h %cI %s' refs/heads/main || :
	fi
	if test -f "$log_file"
	then
		echo "The end of $log_file:"
		tail -n 8 "$log_file" | sed 's/^/  /'
	fi
}

# Check what a cycle needs, so that a wrong endpoint, a missing login or a
# credential that Git would ask for shows before a cycle runs into it.
# Nothing is changed, except that the helper is downloaded if it is not here
# yet.  The endpoint is never printed.
check_setup () {
	# Some of the commands below have the endpoint in them.
	{ set +x; } 2>/dev/null
	failed=0
	ok () { echo "ok: $*"; }
	fail () { echo "FAIL: $*"; failed=$((failed + 1)); }

	if ! err=$(take_endpoint 2>&1)
	then
		fail "$err"
	else
		take_endpoint
		case ${AZURE_OPENAI_ENDPOINT-} in
		https://?*) ok "The endpoint of Azure OpenAI is set" ;;
		'') fail "There is no endpoint: set AZURE_OPENAI_ENDPOINT or put it on the first line of ~/.lore-git-md-endpoint" ;;
		*) fail "The endpoint of Azure OpenAI is not an https URL" ;;
		esac
	fi

	# A helper that cannot be installed ends the check with the error of the
	# command that failed.
	install_helper
	ok "The helper is here: ${cache_dir##*/}/$name"

	for url in $source_url $target_url
	do
		if err=$(git ls-remote --exit-code "$url" HEAD 2>&1)
		then
			ok "$url can be read"
		else
			fail "$url cannot be read: $err"
		fi
	done

	if ! test -d "$target_repo"
	then
		echo "skipped: There is no clone of the corpus yet, so no push to try"
	elif err=$(target_git push --dry-run origin refs/heads/main 2>&1)
	then
		ok "The corpus can be pushed to"
	else
		fail "The corpus cannot be pushed to: $err"
	fi

	if test -n "${AZURE_OPENAI_ENDPOINT-}"
	then
		if reply=$(test-prompt --azure-openai --azure-cli-token \
			'Reply with the single word ok.' 2>&1)
		then
			ok "The model answered a tiny request: ${reply##*$'\n'}"
		else
			fail "The model did not answer a tiny request:" \
				"${reply//"$AZURE_OPENAI_ENDPOINT"/<endpoint>}"
		fi
	fi

	if test $failed -eq 0
	then
		echo "All checks passed"
	else
		echo "$failed check(s) failed"
		return 1
	fi
}

# Run one cycle after the other.  A cycle that fails is reported, and the
# next one starts when it is due.  Every cycle is a process of its own:
# the shell ignores `set -e` in a function that is called like
# `cycle || ...`.  The work directory is passed on as an absolute path, as
# a relative one would be taken from inside the work directory itself.
run_forever () {
	while :
	do
		started=$SECONDS
		status=0
		LORE_GIT_MD_WORK_DIR=$work_dir "$BASH" "$script" \
			${debug:+--debug} --once || status=$?
		test $status -eq 0 || say "Cycle failed with status $status"

		remaining=$((3600 - (SECONDS - started)))
		test $remaining -le 0 || sleep $remaining
	done
}

if test -n "$debug"
then
	DIGESTIVE_TRACE_DIR=$work_dir/trace/$(date -u +%Y%m%dT%H%M%SZ)
	export DIGESTIVE_TRACE_DIR RUST_BACKTRACE=1
	set -x
fi

# The number of arguments is part of the pattern, so that one that is out of
# place, such as --debug after --once, is an error and not ignored.
case "$#:${1-}" in
0:) run_forever ;;
1:--once) run_once ;;
1:--check) check_setup ;;
1:--status) show_status ;;
1:--register-task) register_task ;;
1:--start-in-tmux) start_in_tmux ;;
*) die "Usage: $0 [--debug] [--once | --check | --status | --register-task | --start-in-tmux]" ;;
esac
