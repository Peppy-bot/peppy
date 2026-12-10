#!/bin/sh
set -eu

# Makes apt in a peppy base image, and in every build on top of it, install
# the Ubuntu packages of one dated snapshot (https://snapshot.ubuntu.com),
# with the package files of the regular Ubuntu mirror, and install the
# packages of the regular mirror while the snapshot service does not answer.
#
#   apt_snapshot.sh setup <snapshot id> [<package>...]
#   apt_snapshot.sh select <snapshot URI> <regular mirror URI>
#   apt_snapshot.sh probe-snapshot <snapshot id>
#   apt_snapshot.sh probe-fallback <snapshot id>
#
# A snapshot id is a UTC time in the form YYYYMMDDTHHMMSSZ. The index and the
# package files of a snapshot do not change, so they agree at all times. The
# regular mirror (archive.ubuntu.com on amd64, ports.ubuntu.com on arm64) is a
# set of hosts that are not in the same state for some hours after Ubuntu
# publishes an update: an index from one host and a package file from another
# fail an install with HTTP 404.
#
# The snapshot and the regular mirror are two states of the archive, so apt
# reads the indexes of one of them alone from an update of the index to the
# next one. The release file of a suite lists the size and the hash of each
# index, and an index names one version of each package. A release file of the snapshot
# with an index of the regular mirror stops apt with `File has unexpected
# size`, and an index of the snapshot names package versions that the regular
# mirror does not hold any more.
#
# `setup` runs in the build of a base image, as the one step that touches apt.
# It names the snapshot as the only source of apt, brings every package of the
# image to its version in the snapshot, installs the packages it is given, and
# stops the build unless the image passes its checks. Then it prepares every
# build on top of the image:
#
# - The sources of apt are a mirror list (see apt-transport-mirror(1)), which
#   names the source that apt reads.
# - A hook of apt runs `select` before each update of the index.
# - This script and apt_get_retry.sh, of the same directory, stay in the
#   image. apt_get_retry.sh is the `apt-get` of the image: it runs a command
#   again when a download of it failed.
#
# `select` asks the snapshot service for the release file of each suite. When
# it gets them all, it writes the snapshot into the mirror list. If not, it
# writes the regular mirror. apt reads the mirror list after its hooks, so
# that update and each install after it read the index of the selected
# source alone. When
# the source is not the one of the update before, `select` first removes the
# indexes that apt holds: the two sources have one name for apt, and apt
# keeps a release file that it has when a source offers an older one. While
# the snapshot answers, a build installs the same packages each time and
# upgrades no package of the image. While it does not, a build installs the
# packages of the regular mirror. `select` changes nothing when the sources
# of apt do not read the mirror list, as in a recipe that wrote its own. It
# knows the source of the indexes from the mirror list of the image, so the
# indexes must stay in the image: a build that keeps them in a cache of its
# own can give apt the indexes of another source than the list names.
#
# The mirror list of the snapshot names the regular mirror before it, for
# package files alone. A package file has one content under its name in each
# state of the archive, and apt checks each package file against the size and
# the hash that the index of the snapshot gives, whichever host serves it.
# apt reads each index from the snapshot, and asks the regular mirror for
# each package file first, and the snapshot for a package file that the
# regular mirror does not serve: the versions that Ubuntu replaced after the
# snapshot. A build installs the versions of the snapshot at the speed of the
# regular mirror, while the snapshot service is slow or answers HTTP 503 for
# package files. Where the network drops the connections to the regular
# mirror, apt waits for its connection timeout one time in each command,
# then reads the package files from the snapshot. When neither host serves a package file, the apt-get of the
# image runs the command again (see MIRROR_LIST_FILE in apt_get_retry.sh).
#
# `probe-snapshot` and `probe-fallback` run in a container of a published base
# image. Each checks that apt reads the mirror list alone, updates the index,
# checks the source that the update selected, and installs one package. The
# release scripts run `probe-snapshot` with the name of the regular mirror
# resolved to an address that does not answer, so it passes only when the
# snapshot serves every file, and `probe-fallback` with the name of the
# snapshot service resolved to that address, so it passes only when the
# regular mirror serves every file (see scripts/functions/docker.py).
#
# The tests of the release scripts replace the paths and the addresses below
# through the variables that give them: directories of their own, a stand-in
# for the apt-helper, and a local archive in the two states.

SNAPSHOT_ARCHIVE="${APT_SNAPSHOT_ARCHIVE:-https://snapshot.ubuntu.com/ubuntu}"

APT_ETC_DIR="${APT_ETC_DIR:-/etc/apt}"
SOURCES_FILE="$APT_ETC_DIR/sources.list.d/ubuntu.sources"
MIRROR_LIST_FILE="$APT_ETC_DIR/peppy-ubuntu-mirrors.txt"
APT_CONF_FILE="$APT_ETC_DIR/apt.conf.d/90peppy-apt-snapshot"
SELECT_HOOK_FILE="$APT_ETC_DIR/apt.conf.d/91peppy-apt-select-source"

# The URI under which apt names the files of the mirror list.
MIRROR_LIST_URI="mirror+file:$MIRROR_LIST_FILE/"

# Where apt keeps the release files and the indexes of its sources.
APT_LISTS_DIR="${APT_LISTS_DIR:-/var/lib/apt/lists}"

# Where this script and the apt-get of the image stay in a base image.
INSTALLED_SCRIPT="/usr/local/lib/peppy/apt_snapshot.sh"
INSTALLED_APT_GET="/usr/local/bin/apt-get"
APT_GET_RETRY_SCRIPT="apt_get_retry.sh"

# Downloads one file with the methods and the configuration of apt.
APT_HELPER="${APT_HELPER:-/usr/lib/apt/apt-helper}"

# The longest wait of `select` for one answer of the snapshot service.
SELECT_TIMEOUT_SECONDS=15

# A small package of `universe` that no base image holds.
PROBE_PACKAGE="hello"

# The apt-get options of the build of a base image, where apt reads the
# snapshot alone: apt tries a download again, three times, after a refused
# connection or a timeout.
SETUP_RETRIES="-o Acquire::Retries=3"

fail() {
    echo "apt_snapshot.sh: error: $*" >&2
    exit 1
}

usage() {
    fail "usage: apt_snapshot.sh setup <snapshot id> [<package>...] | apt_snapshot.sh select <snapshot URI> <regular mirror URI> | apt_snapshot.sh probe-snapshot <snapshot id> | apt_snapshot.sh probe-fallback <snapshot id>"
}

require_snapshot_id() {
    if ! printf '%s\n' "$1" | grep -Eqx '[0-9]{8}T[0-9]{6}Z'; then
        fail "'$1' is not a snapshot id: give a UTC time as YYYYMMDDTHHMMSSZ"
    fi
}

snapshot_uri() {
    printf '%s/%s/' "$SNAPSHOT_ARCHIVE" "$1"
}

regular_mirror_uri() {
    if [ -n "${APT_REGULAR_MIRROR:-}" ]; then
        printf '%s' "$APT_REGULAR_MIRROR"
        return
    fi
    architecture=$(dpkg --print-architecture)
    case "$architecture" in
        amd64) printf '%s' "http://archive.ubuntu.com/ubuntu/" ;;
        arm64) printf '%s' "http://ports.ubuntu.com/ubuntu-ports/" ;;
        *) fail "no regular Ubuntu mirror is known for the architecture $architecture" ;;
    esac
}

# The mirror list of the snapshot at the URI $1, with the regular mirror at
# the URI $2 first for package files. apt tries the mirror with the lowest
# priority first, and `type:deb` limits a mirror to package files.
snapshot_mirror_list() {
    printf '%s\tpriority:1 type:deb\n%s\tpriority:2' "$2" "$1"
}

# One stanza for every suite of the release. The snapshot and the mirror list
# hold the packages of amd64 and of arm64 under the same URI.
write_sources() {
    # shellcheck source=/dev/null
    . /etc/os-release
    cat > "$SOURCES_FILE" <<EOF
Types: deb
URIs: $1
Suites: ${VERSION_CODENAME} ${VERSION_CODENAME}-updates ${VERSION_CODENAME}-backports ${VERSION_CODENAME}-security
Components: main universe restricted multiverse
Signed-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg
EOF
}

# Whether the sources of apt read the mirror list.
sources_read_mirror_list() {
    [ -f "$SOURCES_FILE" ] && grep -q -x -F "URIs: $MIRROR_LIST_URI" "$SOURCES_FILE"
}

# Removes each release file and each index that apt holds, also the ones of
# a download that did not end. It keeps the directories of apt and the lock
# that an update holds. The `/` makes find read a directory that is a
# symbolic link.
remove_indexes() {
    [ -d "$APT_LISTS_DIR" ] || return 0
    find "$APT_LISTS_DIR/" -type f ! -name lock -delete
}

# The suites that the sources of apt name.
source_suites() {
    suites=$(sed -n 's/^Suites: //p' "$SOURCES_FILE") || fail "$SOURCES_FILE cannot be read"
    [ -n "$suites" ] || fail "$SOURCES_FILE names no suite"
    printf '%s' "$suites"
}

write_apt_conf() {
    cat > "$APT_CONF_FILE" <<'EOF'
// Written by scripts/base_images/apt_snapshot.sh of peppy.

// A phased update of Ubuntu reaches a share of the machines, which apt picks
// from the machine id. Every build reads the newest version of the snapshot,
// with or without a machine id.
APT::Get::Always-Include-Phased-Updates "true";

// An update of the index that does not get an index stops with an error.
// Without this line it ends as a success, and the install after it does not
// find its packages.
APT::Update::Error-Mode "any";

// apt does not try a download again. The apt-get of the image runs the full
// command again when a download of it failed, also after an HTTP 5xx answer,
// which apt 2.8 does not try again whatever this number is.
Acquire::Retries "0";
EOF
}

# The hook that selects the source of apt before each update of the index.
# $1 is the URI of the snapshot, and $2 the URI of the regular mirror.
write_select_hook() {
    cat > "$SELECT_HOOK_FILE" <<EOF
// Written by scripts/base_images/apt_snapshot.sh of peppy.

// Before each update of the index, the script writes the source of that
// update into $MIRROR_LIST_FILE: the snapshot while the snapshot service
// answers, else the regular mirror. apt reads every index from that source.
// With the snapshot, it reads each package file from the regular mirror, and
// from the snapshot when the regular mirror does not serve it, checked
// against the index of the snapshot.
APT::Update::Pre-Invoke { "sh $INSTALLED_SCRIPT select '$1' '$2'"; };
EOF
}

# Keeps this script, which the hook runs, and the apt-get of the image.
install_build_scripts() {
    script_dir=$(dirname "$0")
    install -D -m 0755 "$0" "$INSTALLED_SCRIPT"
    install -D -m 0755 "$script_dir/$APT_GET_RETRY_SCRIPT" "$INSTALLED_APT_GET"
}

# The snapshot service answers over HTTPS only, and the Ubuntu image has no CA
# certificates. This one install reads the snapshot without a check of the
# certificate of the server. apt still checks the signature of the index
# against the Ubuntu archive key of the image, and each package against the
# index, as it does for the regular mirror over HTTP. The update that ends
# this reads the index again with the check of the certificate, so every
# later install works from an index of the real server.
install_ca_certificates() {
    no_peer_check="-o Acquire::https::Verify-Peer=false -o Acquire::https::Verify-Host=false"
    # shellcheck disable=SC2086
    apt-get $SETUP_RETRIES $no_peer_check update --error-on=any
    # shellcheck disable=SC2086
    apt-get $SETUP_RETRIES $no_peer_check install -y --no-install-recommends ca-certificates
    # shellcheck disable=SC2086
    apt-get $SETUP_RETRIES update --error-on=any
}

# Stops unless every index that apt reads is under the repository URI $1.
# apt names the indexes of all its sources without a download, one per line,
# as `'<uri>' <file name> <size>`. The path of an index starts with `dists/`
# under the URI of its repository.
require_only_source() {
    expected=$1
    index_uris=$(apt-get update --print-uris)
    [ -n "$index_uris" ] || fail "apt has no source"

    other_repositories=""
    while read -r quoted_uri _; do
        uri=${quoted_uri#\'}
        uri=${uri%\'}
        repository=${uri%%dists/*}
        if [ "$repository" = "$expected" ]; then
            continue
        fi
        case "$other_repositories" in
            *"
  ${repository}"*) ;;
            *) other_repositories="${other_repositories}
  ${repository}" ;;
        esac
    done <<EOF
$index_uris
EOF

    [ -z "$other_repositories" ] || fail "apt reads a source other than ${expected}:${other_repositories}"
}

# Stops unless the mirror list is $1, the list of a selected source. $2 says
# what that source is.
require_selected_source() {
    found=$(cat "$MIRROR_LIST_FILE") || fail "$MIRROR_LIST_FILE cannot be read"
    [ "$found" = "$1" ] || fail "$MIRROR_LIST_FILE is not the mirror list of $2:
${found}"
}

# Stops unless every installed package is at its version in the index.
require_no_pending_upgrade() {
    simulated=$(apt-get --simulate dist-upgrade)
    pending=$(printf '%s\n' "$simulated" | grep '^Inst ' || true)
    [ -z "$pending" ] || fail "the snapshot $1 upgrades packages of the image:
${pending}"
}

# Whether the snapshot service serves the release file of each suite of $2
# from the snapshot at the URI $1. It says which file it did not get, and why.
snapshot_answers() {
    answers_dir=$(mktemp -d) || fail "no directory for the answers of the snapshot service"
    for suite in $2; do
        release_file="${1}dists/${suite}/Release"
        if answer=$("$APT_HELPER" \
            -o Acquire::Retries=0 \
            -o "Acquire::http::Timeout=$SELECT_TIMEOUT_SECONDS" \
            -o "Acquire::https::Timeout=$SELECT_TIMEOUT_SECONDS" \
            download-file "$release_file" "$answers_dir/$suite" 2>&1); then
            continue
        fi
        rm -rf "$answers_dir"
        echo "apt_snapshot.sh: the snapshot service did not serve ${release_file}:" >&2
        # With two spaces before each line: the apt-get of the image reads a
        # line that starts with `E: Failed to fetch` as a failed download of
        # its own command.
        printf '%s\n' "$answer" | sed 's/^/  /' >&2
        return 1
    done
    rm -rf "$answers_dir"
}

# Writes the mirror list of the source of the next update of the index: the
# snapshot at the URI $1, with the regular mirror at the URI $2 first for
# package files, when the snapshot service answers, else the regular mirror
# alone. The list is written in one move, so apt never reads a part of it.
select_source() {
    if ! sources_read_mirror_list; then
        echo "apt_snapshot.sh: $SOURCES_FILE does not read $MIRROR_LIST_FILE: no source to select" >&2
        return 0
    fi
    # Read before the question below: the shell does not stop for a command
    # that fails in the condition of an `if`.
    suites=$(source_suites)
    if snapshot_answers "$1" "$suites"; then
        selected=$(snapshot_mirror_list "$1" "$2")
        echo "apt_snapshot.sh: apt reads the Ubuntu snapshot $1, and package files from the regular Ubuntu mirror $2 first" >&2
    else
        selected=$2
        echo "apt_snapshot.sh: apt reads the regular Ubuntu mirror ${selected}" >&2
    fi

    # The indexes of the source of the update before name files that the
    # selected source does not hold.
    previous=""
    if [ -f "$MIRROR_LIST_FILE" ]; then
        previous=$(cat "$MIRROR_LIST_FILE")
    fi
    if [ "$previous" != "$selected" ]; then
        remove_indexes
    fi

    new_list=$(mktemp "${MIRROR_LIST_FILE}.XXXXXX")
    printf '%s\n' "$selected" > "$new_list"
    chmod 0644 "$new_list"
    mv "$new_list" "$MIRROR_LIST_FILE"
}

setup() {
    snapshot_id=$1
    shift
    snapshot=$(snapshot_uri "$snapshot_id")
    regular_mirror=$(regular_mirror_uri)

    # First, so that each apt-get command below is the apt-get of the image,
    # which runs a command again when a download of it failed.
    install_build_scripts
    write_sources "$snapshot"
    write_apt_conf
    install_ca_certificates
    # shellcheck disable=SC2086
    apt-get $SETUP_RETRIES dist-upgrade -y
    if [ "$#" -gt 0 ]; then
        # shellcheck disable=SC2086
        apt-get $SETUP_RETRIES install -y --no-install-recommends "$@"
    fi
    require_only_source "$snapshot"
    # shellcheck disable=SC2086
    apt-get $SETUP_RETRIES update --error-on=any
    require_no_pending_upgrade "$snapshot_id"

    printf '%s\n' "$(snapshot_mirror_list "$snapshot" "$regular_mirror")" > "$MIRROR_LIST_FILE"
    write_sources "$MIRROR_LIST_URI"
    require_only_source "$MIRROR_LIST_URI"
    write_select_hook "$snapshot" "$regular_mirror"
    remove_indexes
}

probe_snapshot() {
    snapshot=$(snapshot_uri "$1")
    regular_mirror=$(regular_mirror_uri)
    require_only_source "$MIRROR_LIST_URI"
    apt-get update
    require_selected_source "$(snapshot_mirror_list "$snapshot" "$regular_mirror")" "the snapshot $1"
    require_no_pending_upgrade "$1"
    apt-get install -y --no-install-recommends "$PROBE_PACKAGE"
}

# The regular mirror is newer than the snapshot, so its index can upgrade
# packages of the image.
probe_fallback() {
    regular_mirror=$(regular_mirror_uri)
    require_only_source "$MIRROR_LIST_URI"
    apt-get update
    require_selected_source "$regular_mirror" "the regular mirror"
    apt-get install -y --no-install-recommends "$PROBE_PACKAGE"
}

[ "$#" -ge 1 ] || usage
mode=$1
shift

case "$mode" in
    setup)
        [ "$#" -ge 1 ] || usage
        require_snapshot_id "$1"
        setup "$@"
        ;;
    select)
        [ "$#" -eq 2 ] || usage
        select_source "$1" "$2"
        ;;
    probe-snapshot)
        [ "$#" -eq 1 ] || usage
        require_snapshot_id "$1"
        probe_snapshot "$1"
        ;;
    probe-fallback)
        [ "$#" -eq 1 ] || usage
        require_snapshot_id "$1"
        probe_fallback "$1"
        ;;
    *) usage ;;
esac
