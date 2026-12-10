#!/bin/sh
set -u

# The apt-get of a peppy base image. apt_snapshot.sh puts this script before
# the apt-get of Ubuntu on the PATH of the image, as /usr/local/bin/apt-get.
#
# It runs the apt-get of Ubuntu with the arguments it is given. When a
# download of that command failed for a cause that a new request can correct,
# it runs the same command again, after a pause, until the command passes or
# the tries are used. A download that the archive refuses with an HTTP 4xx
# answer starts no new run (see ANSWER_NO_NEW_REQUEST_CORRECTS), unless it is
# a package file of a mirror list of several mirrors (see MIRROR_LIST_FILE).
# A command that fails for another cause, and a command that passes, end at
# once. It ends with the exit status of the last run.
#
# apt 2.8 tries a download again by itself only after a refused connection or
# a timeout, and never after an HTTP 5xx answer. One such answer of the
# archive stops an install, and the build of a node container with it. apt
# keeps each file that it got, so a new run asks for the missing files only,
# and a build passes while the archive refuses a part of the requests.
#
# A new run of `apt-get update` selects its source again (see the hook that
# apt_snapshot.sh writes). A new run of another command reads the index of
# the last update, so the packages it installs are the versions of that
# index.
#
# apt writes one line that starts with DOWNLOAD_FAILURE on its error output
# for each file that it did not get. The images hold no translation of apt, so
# the text is the same in each of them. The script keeps the error output of
# a run in a file and writes it when the run ends, after the output of that
# run. A pipe in its place would stay open, and this script would wait, as
# long as a process that a package started holds the error output.
#
# PEPPY_APT_CACHE names a directory where apt keeps the package files that it
# downloads, in place of /var/cache/apt/archives. The peppy daemon sets it in
# a node container build, to a directory of the node and the architecture of
# the build that outlives the build, so a build after a failed one downloads
# only the package files that it lacks.
#
# - apt stops at once when another process holds the lock of that directory,
#   so each run first takes a lock of its own on the directory (flock(1)),
#   which waits while another build of the node uses it. With `--close`, the
#   processes that a package starts do not hold that lock. When flock(1)
#   cannot lock the directory, apt keeps the package files in the build.
# - apt downloads as the user root (APT::Sandbox::User). Its default user,
#   _apt, owns the directory of partial downloads with mode 0700, which the
#   daemon, outside the user namespace of the build, cannot remove.

REAL_APT_GET="${REAL_APT_GET:-/usr/bin/apt-get}"
DOWNLOAD_FAILURE="E: Failed to fetch"

# An HTTP 4xx answer in the line of a failed download, between two spaces on
# each side. With it the server refuses the request itself: a file that the
# archive does not hold (404), a refused access (403). A new request to a
# snapshot gets the same answer, and a recipe with a wrong package or source
# must stop at once, not after each run. On the regular mirror, a 404 can
# also come from a host that is not yet in the state of the index, for some
# hours after Ubuntu publishes an update: such an install stops too, as an
# install without this script does. 408 and 429 are not in the pattern: the
# server waited too long for the request, or got too many.
ANSWER_NO_NEW_REQUEST_CORRECTS='  4(0[0-79]|1[0-9]|2[0-8]|[3-9][0-9])  '

# The mirror list of apt (see apt_snapshot.sh). With the snapshot selected, it
# names the regular mirror for package files, then the snapshot. When each
# mirror fails a package file, the line of apt gives the answer of the first
# mirror with the URI of the last one: an HTTP 404 of the regular mirror, which
# does not hold a version that Ubuntu replaced after the snapshot, beside the
# URI of the snapshot, which answered HTTP 503. That answer says nothing of
# the snapshot, which holds each file that its index names, so a failed
# package file under the URI of the last mirror of a list of several mirrors
# starts a new run whatever its answer.
MIRROR_LIST_FILE="${APT_ETC_DIR:-/etc/apt}/peppy-ubuntu-mirrors.txt"

# The command runs TRIES times at most. The pause before a new run starts at
# FIRST_PAUSE_SECONDS and doubles each time, up to LONGEST_PAUSE_SECONDS: 5,
# 10, 20 and four times 30 seconds, 155 seconds in all.
TRIES=8
FIRST_PAUSE_SECONDS=5
LONGEST_PAUSE_SECONDS=30

run_dir=$(mktemp -d) || exit 1
trap 'rm -rf "$run_dir"' EXIT
errors="$run_dir/errors"

# The command as the build wrote it, for the lines of this script.
command_text="$*"

# The exit status of `flock --nonblock` when another process holds the lock.
FLOCK_CONFLICT=1

# Whether flock(1) can lock the directory $1, now or once another build
# releases it. apt reads its partial downloads from a directory that must
# exist.
can_cache_in() {
    mkdir -p "$1/partial" || return 1
    flock --nonblock --close "$1" true
    lock_status=$?
    [ "$lock_status" -eq 0 ] || [ "$lock_status" -eq "$FLOCK_CONFLICT" ]
}

archives_dir="${PEPPY_APT_CACHE:-}"
if [ -n "$archives_dir" ]; then
    if can_cache_in "$archives_dir"; then
        set -- -o "Dir::Cache::Archives=$archives_dir/" -o "APT::Sandbox::User=root" "$@"
    else
        echo "apt-get: $archives_dir cannot hold package files: they stay in the build alone" >&2
        archives_dir=""
    fi
fi

# Runs the apt-get of Ubuntu once, with the input and the output of this
# script. Writes its error output when it ends, and returns its exit status.
run_apt_get() {
    if [ -z "$archives_dir" ]; then
        "$REAL_APT_GET" "$@" 2> "$errors"
    else
        if ! flock --nonblock --close "$archives_dir" true; then
            echo "apt-get: waiting for another build that uses $archives_dir" >&2
        fi
        flock --close "$archives_dir" "$REAL_APT_GET" "$@" 2> "$errors"
    fi
    apt_get_status=$?
    cat "$errors" >&2
    return "$apt_get_status"
}

# The URI of the last mirror of the mirror list, when it names several
# mirrors.
last_mirror_of_a_list_of_several() {
    [ -f "$MIRROR_LIST_FILE" ] || return 0
    mirrors=$(cut -f1 "$MIRROR_LIST_FILE" | grep -v '^$')
    [ "$(printf '%s\n' "$mirrors" | wc -l)" -gt 1 ] || return 0
    printf '%s\n' "$mirrors" | tail -n 1
}

# Whether the URI $1 of a failed download is a package file under the last
# mirror of a mirror list of several mirrors.
package_file_of_several_mirrors() {
    case "$1" in
        */pool/*) ;;
        *) return 1 ;;
    esac
    last_mirror=$(last_mirror_of_a_list_of_several)
    [ -n "$last_mirror" ] || return 1
    case "$1" in
        "$last_mirror"*) return 0 ;;
        *) return 1 ;;
    esac
}

# Whether the last run did not get a file that a new run can get. The URI of
# a failed download is the fifth word of its line.
a_new_run_can_correct_a_download() {
    failures=$(grep "^$DOWNLOAD_FAILURE" "$errors") || return 1
    while IFS= read -r failure; do
        uri=$(printf '%s\n' "$failure" | cut -d' ' -f5)
        if package_file_of_several_mirrors "$uri"; then
            return 0
        fi
        if ! printf '%s\n' "$failure" | grep -q -E "$ANSWER_NO_NEW_REQUEST_CORRECTS"; then
            return 0
        fi
    done <<FAILURES
$failures
FAILURES
    return 1
}

try=1
pause=$FIRST_PAUSE_SECONDS
while :; do
    run_apt_get "$@"
    status=$?
    if [ "$status" -eq 0 ]; then
        exit 0
    fi
    if ! a_new_run_can_correct_a_download; then
        exit "$status"
    fi
    if [ "$try" -ge "$TRIES" ]; then
        echo "apt-get: a download failed in each of the $TRIES runs of \`apt-get $command_text\`" >&2
        exit "$status"
    fi
    try=$((try + 1))
    echo "apt-get: a download failed: run $try of $TRIES of \`apt-get $command_text\` starts in $pause seconds" >&2
    sleep "$pause"
    pause=$((pause * 2))
    if [ "$pause" -gt "$LONGEST_PAUSE_SECONDS" ]; then
        pause=$LONGEST_PAUSE_SECONDS
    fi
done
