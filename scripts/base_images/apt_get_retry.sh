#!/bin/sh
set -u

# The apt-get of a peppy base image. apt_snapshot.sh puts this script before
# the apt-get of Ubuntu on the PATH of the image, as /usr/local/bin/apt-get.
#
# It runs the apt-get of Ubuntu with the arguments it is given. When a
# download of that command failed for a cause that a new request can correct,
# it runs the same command again, after a pause, until the command passes or
# the tries are used. A download that the archive refuses with an HTTP 4xx
# answer starts no new run (see ANSWER_NO_NEW_REQUEST_CORRECTS). A command
# that fails for another cause, and a command that passes, end at once. It
# ends with the exit status of the last run.
#
# apt 2.8 tries a download again by itself only after a refused connection or
# a timeout, and never after an HTTP 5xx answer. One such answer of the
# archive stops an install, and the build of a node container with it. apt
# keeps each file that it got, so a new run asks for the missing files only,
# and a build passes while the archive refuses a part of the requests.
#
# A new run of `apt-get update` selects its source again (see the hook that
# apt_snapshot.sh writes). A new run of another command reads the source of
# the last update, so the index and the packages come from one source.
#
# apt writes one line that starts with DOWNLOAD_FAILURE on its error output
# for each file that it did not get. The images hold no translation of apt, so
# the text is the same in each of them. The script keeps the error output of
# a run in a file and writes it when the run ends, after the output of that
# run. A pipe in its place would stay open, and this script would wait, as
# long as a process that a package started holds the error output.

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

# The command runs TRIES times at most. The pause before a new run starts at
# FIRST_PAUSE_SECONDS and doubles each time, up to LONGEST_PAUSE_SECONDS: 5,
# 10, 20 and four times 30 seconds, 155 seconds in all.
TRIES=8
FIRST_PAUSE_SECONDS=5
LONGEST_PAUSE_SECONDS=30

run_dir=$(mktemp -d) || exit 1
trap 'rm -rf "$run_dir"' EXIT
errors="$run_dir/errors"

# Runs the apt-get of Ubuntu once, with the input and the output of this
# script. Writes its error output when it ends, and returns its exit status.
run_apt_get() {
    "$REAL_APT_GET" "$@" 2> "$errors"
    apt_get_status=$?
    cat "$errors" >&2
    return "$apt_get_status"
}

# Whether the last run did not get a file that a new run can get.
a_new_run_can_correct_a_download() {
    grep "^$DOWNLOAD_FAILURE" "$errors" \
        | grep -q -v -E "$ANSWER_NO_NEW_REQUEST_CORRECTS"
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
        echo "apt-get: a download failed in each of the $TRIES runs of \`apt-get $*\`" >&2
        exit "$status"
    fi
    try=$((try + 1))
    echo "apt-get: a download failed: run $try of $TRIES of \`apt-get $*\` starts in $pause seconds" >&2
    sleep "$pause"
    pause=$((pause * 2))
    if [ "$pause" -gt "$LONGEST_PAUSE_SECONDS" ]; then
        pause=$LONGEST_PAUSE_SECONDS
    fi
done
