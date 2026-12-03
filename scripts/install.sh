#!/bin/sh
set -eu

# Install peppy from peppy.bot releases.
# Usage:
#   curl -fsSL https://peppy.bot/install.sh | sh
#   curl -fsSL https://peppy.bot/install.sh | sh -s -- ./peppy-x86_64-unknown-linux-gnu.tgz
#   ./install.sh ./peppy-x86_64-unknown-linux-gnu.tgz
#
# Supported platforms: Ubuntu 24.04 or later and the distributions built on
# it, Debian 13 or later (x86_64 and aarch64), Raspberry Pi OS (64-bit,
# based on Debian 13 or later), and macOS on Apple Silicon. On Linux the
# system must be a 64-bit one with glibc 2.38 or later, and of the Raspberry
# Pi boards only those built on the BCM2712 SoC (Raspberry Pi 5, Pi 500,
# Compute Module 5) are supported, whatever the distribution. On any other
# system the script stops before it changes anything.
#
# Environment variables:
#   PEPPY_VERSION            Version to install (default: latest)
#   PEPPY_HOME               Install prefix (default: ~/.peppy)
#   PEPPY_BIN_DIR            Binary install directory (default: $PEPPY_HOME/bin)
#   PEPPY_REPOURL            Base URL for downloads (default: https://peppy.bot)
#   PEPPY_DOWNLOAD_URL       Override full download URL
#   PEPPY_NO_PATH_UPDATE     If set, do not update shell PATH config
#   PEPPY_FORCE_REINSTALL    If set, skip confirmation when daemon is running (for non-interactive installs)
#   PEPPY_NO_ROOT_INSTALL    If set, never use sudo and install no package. Missing deps become hard errors; the AppArmor profile is left to 'peppy container setup'
#   PEPPY_NO_SERVICE_INSTALL If set, skips the installation of the daemon in systemd
#   PEPPY_NO_CONTAINER_SETUP If set, skips the Apptainer container setup, which installs the packages that container nodes need

__wrap__() {
    IS_TTY=false
    if [ -t 1 ]; then
        IS_TTY=true
    fi

    BOLD=""
    DIM=""
    GREEN=""
    CYAN=""
    ORANGE=""
    RESET=""
    if $IS_TTY; then
        BOLD="$(printf '\033[1m')"
        DIM="$(printf '\033[2m')"
        GREEN="$(printf '\033[32m')"
        CYAN="$(printf '\033[36m')"
        ORANGE="$(printf '\033[33m')"
        case "${TERM:-}" in
        *256color* | *24bit* | *truecolor*) ORANGE="$(printf '\033[38;5;208m')" ;;
        esac
        RESET="$(printf '\033[0m')"
    fi

    UTF8=false
    case "${LC_ALL:-${LC_CTYPE:-${LANG:-}}}" in
    *UTF-8* | *utf8* | *UTF8*) UTF8=true ;;
    esac

    PROGRESS_FULL="#"
    PROGRESS_EMPTY="-"
    OK_MARK="OK"
    if $UTF8; then
        PROGRESS_FULL="■"
        PROGRESS_EMPTY="·"
        OK_MARK="✓"
    fi
    PROGRESS_WIDTH=54
    PROGRESS_NEEDS_NEWLINE=false

    repeat_char() {
        COUNT="$1"
        CHAR="$2"
        OUT=""
        I=0
        while [ "$I" -lt "$COUNT" ]; do
            OUT="${OUT}${CHAR}"
            I=$((I + 1))
        done
        printf "%s" "$OUT"
    }

    render_progress() {
        PCT="$1"
        LABEL="${2:-}"
        FILLED=$((PCT * PROGRESS_WIDTH / 100))
        EMPTY=$((PROGRESS_WIDTH - FILLED))
        FILLED_BAR="$(repeat_char "$FILLED" "$PROGRESS_FULL")"
        EMPTY_BAR="$(repeat_char "$EMPTY" "$PROGRESS_EMPTY")"

        if $IS_TTY; then
            printf "\r%s%s%s %3s%%" "$ORANGE" "${FILLED_BAR}${EMPTY_BAR}" "$RESET" "$PCT"
            if [ -n "$LABEL" ]; then
                printf " %s" "$LABEL"
            fi
            # Clear any trailing characters from a previous, longer progress label.
            printf "\033[K"
            PROGRESS_NEEDS_NEWLINE=true
            if [ "$PCT" -ge 100 ]; then
                printf "\n"
                PROGRESS_NEEDS_NEWLINE=false
            fi
        else
            if [ -n "$LABEL" ]; then
                printf "[%3s%%] %s\n" "$PCT" "$LABEL"
            else
                printf "[%3s%%]\n" "$PCT"
            fi
        fi
    }

    flush_progress_line() {
        if $IS_TTY && $PROGRESS_NEEDS_NEWLINE; then
            printf "\n"
            PROGRESS_NEEDS_NEWLINE=false
        fi
    }

    print_banner() {
        if $IS_TTY; then
            printf "\n%s" "$CYAN"
        else
            printf "\n"
        fi
        cat <<'EOF'
██████╗ ███████╗██████╗ ██████╗ ██╗   ██╗
██╔══██╗██╔════╝██╔══██╗██╔══██╗╚██╗ ██╔╝
██████╔╝█████╗  ██████╔╝██████╔╝ ╚████╔╝
██╔═══╝ ██╔══╝  ██╔═══╝ ██╔═══╝   ╚██╔╝
██║     ███████╗██║     ██║        ██║
╚═╝     ╚══════╝╚═╝     ╚═╝        ╚═╝
EOF
        if $IS_TTY; then
            printf "%s\n" "$RESET"
        fi
    }

    mask_credentials() {
        URL="$1"
        echo "$URL" | sed -E 's|://[^:@/]+:[^@/]+@|://***:***@|g'
    }

    is_running_in_container() {
        # Docker creates /.dockerenv in every container
        [ -f /.dockerenv ] && return 0
        # Podman creates /run/.containerenv
        [ -f /run/.containerenv ] && return 0
        # systemd-nspawn, LXC set container= in PID 1's environment
        if [ -r /proc/1/environ ] && tr '\0' '\n' < /proc/1/environ 2>/dev/null | grep -q '^container='; then
            return 0
        fi
        return 1
    }

    ARCHIVE_PATH="${1:-}"
    if [ -n "${ARCHIVE_PATH-}" ]; then
        if [ -n "${2:-}" ]; then
            echo "error: unexpected extra argument '${2}'" >&2
            exit 1
        fi
        case "$ARCHIVE_PATH" in
        -h | --help)
            echo "Usage:"
            echo "  ./install.sh [https://peppy.bot/v0.1.0/peppy-<arch>-<platform>.tgz]"
            echo "  curl -fsSL https://peppy.bot/install.sh | sh -s -- [path/to/archive.tgz]"
            exit 0
            ;;
        '~' | '~'/*) ARCHIVE_PATH="${HOME-}${ARCHIVE_PATH#\~}" ;; # expand tilde
        esac
        if [ ! -f "$ARCHIVE_PATH" ]; then
            echo "error: archive not found: $ARCHIVE_PATH" >&2
            exit 1
        fi
        if [ ! -r "$ARCHIVE_PATH" ]; then
            echo "error: archive not readable: $ARCHIVE_PATH" >&2
            exit 1
        fi
    fi

    VERSION="${PEPPY_VERSION:-latest}"
    PEPPY_HOME="${PEPPY_HOME:-$HOME/.peppy}"
    case "$PEPPY_HOME" in
    '~' | '~'/*) PEPPY_HOME="${HOME-}${PEPPY_HOME#\~}" ;; # expand tilde
    esac
    PEPPY_BIN_DIR="${PEPPY_BIN_DIR:-$PEPPY_HOME/bin}"

    # ---- Platform ----------------------------------------------------------------
    # Everything after this block reads PLATFORM and ARCH, and nothing before it
    # changes the system, so an unsupported machine stops here untouched.

    # os_release_field FIELD FILE: print FIELD of an os-release file, unquoted.
    os_release_field() {
        sed -n "s/^$1=//p" "$2" | head -n 1 | sed -e 's/^"\(.*\)"$/\1/' -e "s/^'\(.*\)'\$/\1/"
    }

    # is_ubuntu_based FILE: 0 when the os-release FILE describes Ubuntu, or a
    # distribution that names Ubuntu in ID_LIKE (Linux Mint, Pop!_OS, ...).
    is_ubuntu_based() {
        [ "$(os_release_field ID "$1")" = "ubuntu" ] && return 0
        for _LIKE in $(os_release_field ID_LIKE "$1"); do
            [ "$_LIKE" = "ubuntu" ] && return 0
        done
        return 1
    }

    # distribution_name FILE: the name of the distribution the os-release
    # FILE describes, for people.
    distribution_name() {
        _NAME="$(os_release_field PRETTY_NAME "$1")"
        echo "${_NAME:-$(os_release_field ID "$1")}"
    }

    SUPPORTED_LINUX="peppy supports Ubuntu 24.04 or later and the distributions built on it, Debian 13 or later, and Raspberry Pi OS (64-bit) on a Raspberry Pi 5."

    # is_debian FILE: 0 when the os-release FILE describes Debian itself. A
    # distribution that only names Debian in ID_LIKE is not Debian: some of
    # them (Devuan) run without systemd, which the peppy service needs.
    is_debian() {
        [ "$(os_release_field ID "$1")" = "debian" ]
    }

    # The device tree of the board the kernel runs on. /proc/device-tree is a
    # link to it. `compatible` names the board, then its SoC, and `model`
    # names the board for people; both hold NUL-terminated strings.
    DEVICE_TREE="/sys/firmware/devicetree/base"

    # is_raspberry_pi_os FILE: 0 when the os-release FILE and the system
    # describe Raspberry Pi OS. Its os-release is the one of Debian (ID=debian
    # in the 64-bit release, ID=raspbian in the 32-bit one), so the
    # /etc/rpi-issue that every Raspberry Pi OS image writes is what tells it
    # apart from Debian.
    is_raspberry_pi_os() {
        [ -f /etc/rpi-issue ] || return 1
        case "$(os_release_field ID "$1")" in
        debian | raspbian) return 0 ;;
        esac
        return 1
    }

    # is_raspberry_pi_board: 0 when the device tree names a Raspberry Pi
    # board (raspberrypi,5-model-b, raspberrypi,4-model-b, ...), whatever
    # the distribution.
    is_raspberry_pi_board() {
        [ -r "$DEVICE_TREE/compatible" ] || return 1
        tr '\0' '\n' <"$DEVICE_TREE/compatible" | grep -q '^raspberrypi,'
    }

    # has_bcm2712_soc: 0 when the device tree names the BCM2712, the SoC of
    # the Raspberry Pi 5, the Pi 500 and the Compute Module 5. Older boards
    # name an older SoC (brcm,bcm2711 on the Raspberry Pi 4).
    has_bcm2712_soc() {
        [ -r "$DEVICE_TREE/compatible" ] || return 1
        tr '\0' '\n' <"$DEVICE_TREE/compatible" | grep -qx 'brcm,bcm2712'
    }

    # board_model: the board name the device tree gives, empty when there is
    # none to read.
    board_model() {
        if [ -r "$DEVICE_TREE/model" ]; then
            tr -d '\0' <"$DEVICE_TREE/model"
        fi
    }

    # require_bcm2712_board: stop unless the device tree names the BCM2712.
    require_bcm2712_board() {
        has_bcm2712_soc && return 0
        _MODEL="$(board_model)"
        echo "error: of the Raspberry Pi boards, peppy supports the Raspberry Pi 5, the Pi 500 and the Compute Module 5 only." >&2
        if [ -n "$_MODEL" ]; then
            echo "       This board is a '${_MODEL}'." >&2
        else
            echo "       The device tree (${DEVICE_TREE}) names no board." >&2
        fi
        exit 1
    }

    # require_64_bit_userland RELEASES: stop unless the packages of this
    # system are built for ARCH. A 64-bit kernel can run a 32-bit system,
    # as the 32-bit Raspberry Pi OS does on a Raspberry Pi 5, and `uname -m`
    # names the architecture of the kernel. Every supported Linux
    # distribution has dpkg, which names the architecture of the packages.
    # RELEASES tells which releases of the distribution peppy supports.
    require_64_bit_userland() {
        case "$ARCH" in
        aarch64) _PACKAGES_ARCH="arm64" ;;
        x86_64) _PACKAGES_ARCH="amd64" ;;
        esac
        _USERLAND_ARCH="$(dpkg --print-architecture 2>/dev/null || true)"
        [ "$_USERLAND_ARCH" = "$_PACKAGES_ARCH" ] && return 0
        echo "error: peppy needs a 64-bit system (${_PACKAGES_ARCH} packages), and the packages of this system are '${_USERLAND_ARCH:-of an unknown architecture}'." >&2
        echo "       $1" >&2
        exit 1
    }

    # The oldest glibc the release archives run on. They are built on Ubuntu
    # 24.04, and peppy, apptainer and apptainer's starter call functions that
    # glibc 2.38 added (__isoc23_strtol), so on an older glibc they cannot
    # start: Ubuntu 22.04 and the distributions built on it (glibc 2.35), or
    # Debian 12 and Raspberry Pi OS based on it (glibc 2.36). The glibc is
    # checked, and not the release in os-release, because a distribution
    # built on Ubuntu numbers its releases its own way (Linux Mint 21 is
    # built on Ubuntu 22.04).
    MIN_GLIBC_VERSION="2.38"

    # glibc_version: the MAJOR.MINOR of this system's glibc (2.41 for
    # "glibc 2.41"), empty when getconf does not give one.
    glibc_version() {
        _GLIBC="$(getconf GNU_LIBC_VERSION 2>/dev/null || true)"
        case "$_GLIBC" in
        "glibc "*.*) _GLIBC="${_GLIBC#glibc }" ;;
        *) return 0 ;;
        esac
        _GLIBC_MAJOR="${_GLIBC%%.*}"
        _GLIBC_MINOR="${_GLIBC#*.}"
        _GLIBC_MINOR="${_GLIBC_MINOR%%[!0-9]*}"
        case "$_GLIBC_MAJOR" in
        '' | *[!0-9]*) return 0 ;;
        esac
        [ -n "$_GLIBC_MINOR" ] || return 0
        echo "${_GLIBC_MAJOR}.${_GLIBC_MINOR}"
    }

    # version_at_least VERSION MINIMUM: 0 when the MAJOR.MINOR VERSION is
    # MINIMUM or later.
    version_at_least() {
        [ "${1%.*}" -gt "${2%.*}" ] && return 0
        [ "${1%.*}" -eq "${2%.*}" ] && [ "${1#*.}" -ge "${2#*.}" ]
    }

    # require_glibc FILE RELEASES: stop unless this system has the glibc the
    # release archives need. FILE is the os-release that names the system,
    # and RELEASES tells which releases of it peppy supports.
    require_glibc() {
        _GLIBC_VERSION="$(glibc_version)"
        if [ -z "$_GLIBC_VERSION" ]; then
            echo "error: cannot read the glibc version of this system (getconf GNU_LIBC_VERSION)." >&2
            echo "       peppy needs glibc ${MIN_GLIBC_VERSION} or later." >&2
            exit 1
        fi
        if ! version_at_least "$_GLIBC_VERSION" "$MIN_GLIBC_VERSION"; then
            echo "error: '$(distribution_name "$1")' has glibc ${_GLIBC_VERSION}, and peppy needs glibc ${MIN_GLIBC_VERSION} or later." >&2
            echo "       $2" >&2
            exit 1
        fi
    }

    PLATFORM="$(uname -s)"
    ARCH="$(uname -m)"

    case "${ARCH-}" in
    arm64 | aarch64) ARCH="aarch64" ;;
    x86_64 | amd64) ARCH="x86_64" ;;
    *)
        echo "error: unsupported architecture '$ARCH' (peppy supports x86_64 and aarch64)" >&2
        exit 1
        ;;
    esac

    if [ "${PLATFORM-}" = "Darwin" ]; then
        if [ "$ARCH" != "aarch64" ]; then
            echo "error: macOS is supported only on Apple Silicon (aarch64/arm64)" >&2
            exit 1
        fi
        PLATFORM="apple-darwin"
    elif [ "${PLATFORM-}" = "Linux" ]; then
        # The os-release specification reads /etc/os-release first and falls
        # back to /usr/lib/os-release.
        OS_RELEASE=""
        for _CANDIDATE in /etc/os-release /usr/lib/os-release; do
            if [ -r "$_CANDIDATE" ]; then
                OS_RELEASE="$_CANDIDATE"
                break
            fi
        done
        if [ -z "$OS_RELEASE" ]; then
            echo "error: cannot identify this Linux distribution (no /etc/os-release or /usr/lib/os-release)." >&2
            echo "       ${SUPPORTED_LINUX}" >&2
            exit 1
        fi
        if is_raspberry_pi_os "$OS_RELEASE"; then
            SUPPORTED_RELEASES="peppy supports Raspberry Pi OS (64-bit) based on Debian 13 (trixie) or later."
        elif is_ubuntu_based "$OS_RELEASE"; then
            SUPPORTED_RELEASES="peppy supports Ubuntu 24.04 or later and the distributions built on it."
        elif is_debian "$OS_RELEASE"; then
            SUPPORTED_RELEASES="peppy supports Debian 13 (trixie) or later."
        else
            echo "error: unsupported Linux distribution '$(distribution_name "$OS_RELEASE")'." >&2
            echo "       ${SUPPORTED_LINUX}" >&2
            exit 1
        fi
        # The checks go from the one only new hardware fixes, to the one a
        # new install fixes, to the one an upgrade fixes. Raspberry Pi OS
        # runs on Raspberry Pi boards only, so it also stops on a device tree
        # that names no board.
        if is_raspberry_pi_os "$OS_RELEASE" || is_raspberry_pi_board; then
            require_bcm2712_board
        fi
        require_64_bit_userland "$SUPPORTED_RELEASES"
        require_glibc "$OS_RELEASE" "$SUPPORTED_RELEASES"
        PLATFORM="unknown-linux-gnu"
    else
        echo "error: unsupported platform '$PLATFORM' (only macOS and Linux are supported)" >&2
        exit 1
    fi

    # Detect running daemon and warn before overwriting
    DAEMON_RUNNING=false
    if command -v pgrep >/dev/null 2>&1; then
        if pgrep -x peppy >/dev/null 2>&1 || pgrep -x honezd >/dev/null 2>&1; then
            DAEMON_RUNNING=true
        fi
    elif command -v ps >/dev/null 2>&1; then
        # shellcheck disable=SC2009
        if ps -e -o comm= 2>/dev/null | grep -qxE 'peppy|honezd'; then
            DAEMON_RUNNING=true
        fi
    fi

    if $DAEMON_RUNNING; then
        echo ""
        echo "warning: The peppy daemon is currently running."
        echo "         Installing will stop the daemon before proceeding."
        echo ""

        if [ -n "${PEPPY_FORCE_REINSTALL:-}" ]; then
            : # Skip confirmation in non-interactive reinstall mode
        elif [ -t 0 ] || { [ -c /dev/tty ] && : </dev/tty; } 2>/dev/null; then
            printf "Do you want to continue? [y/N] "
            read -r REPLY </dev/tty
            case "$REPLY" in
            [Yy] | [Yy][Ee][Ss]) ;;
            *)
                echo "Installation aborted."
                exit 0
                ;;
            esac
        else
            echo "error: cannot prompt for confirmation (no terminal available)." >&2
            echo "       Set PEPPY_FORCE_REINSTALL=1 to skip this check." >&2
            exit 1
        fi

        echo "Stopping peppy daemon..."
        if [ -x "$PEPPY_BIN_DIR/peppy" ]; then
            "$PEPPY_BIN_DIR/peppy" service stop >/dev/null 2>&1 || true
            "$PEPPY_BIN_DIR/peppy" service uninstall >/dev/null 2>&1 || true
        fi
    fi

    REPOURL="${PEPPY_REPOURL:-https://peppy.bot}"

    # ---- Shared helpers for sudo operations ------------------------------------
    # prompt_sudo_consent: show labels and get user consent (Y/n). Does not execute.
    prompt_sudo_consent() {
        _LABELS="$1"
        echo ""
        echo "peppy requires the following system changes:"
        printf '%b' "$_LABELS"
        echo ""

        if [ -t 0 ]; then
            printf "Apply these changes now? (requires sudo) [Y/n] "
            read -r REPLY
            case "$REPLY" in
            [Nn] | [Nn][Oo])
                echo "" >&2
                echo "error: peppy cannot run without these system changes." >&2
                echo "       Apply them manually and re-run the installer." >&2
                exit 1
                ;;
            esac
        else
            echo "Proceeding automatically (non-interactive mode)."
        fi
    }

    # cache_sudo_credentials: prime sudo's credential cache so later privileged
    # calls (including retries) do not each re-prompt for a password. No-op when
    # already root, when sudo is not installed, or when sudo runs a command
    # with no password. `sudo -v` is not run in that last case: it asks for a
    # password unless every sudoers entry of the user has NOPASSWD, and a cloud
    # image gives its user a NOPASSWD entry beside the `%sudo` entry of the
    # distribution, which has none.
    cache_sudo_credentials() {
        if [ "$(id -u)" -eq 0 ] || ! command -v sudo >/dev/null 2>&1; then
            return 0
        fi
        if sudo -n true 2>/dev/null; then
            return 0
        fi
        sudo -v
    }

    # run_privileged: run a shell command string as root, via sudo when not
    # already root. Returns the command's own exit status. Callers handle
    # consent (prompt_sudo_consent) and caching (cache_sudo_credentials).
    run_privileged() {
        if [ "$(id -u)" -eq 0 ]; then
            sh -c "$1"
        elif command -v sudo >/dev/null 2>&1; then
            sudo sh -c "$1"
        else
            sudo_required
        fi
    }

    # run_privileged_command: run one command, given as its arguments, as
    # root. No shell reads the arguments, so a value in them stays one
    # argument.
    run_privileged_command() {
        if [ "$(id -u)" -eq 0 ]; then
            "$@"
        elif command -v sudo >/dev/null 2>&1; then
            sudo -- "$@"
        else
            sudo_required
        fi
    }

    sudo_required() {
        echo "" >&2
        echo "error: sudo is required to apply system changes (not running as root)." >&2
        echo "       Either run this script as root or install sudo." >&2
        exit 1
    }

    # apply_sudo_fixes: execute a package fix command as root. Consent must
    # already have been obtained.
    apply_sudo_fixes() {
        _FIXES="$1"
        _SUCCESS_MSG="$2"

        cache_sudo_credentials
        if ! run_privileged "$_FIXES"; then
            echo "" >&2
            echo "error: failed to apply system changes." >&2
            exit 1
        fi
        echo "$_SUCCESS_MSG"
    }

    # enable_linger: enable systemd linger for a user, retrying briefly. logind
    # can be momentarily unreachable right after dbus-user-session is installed
    # (the system bus and the user manager are still settling), which makes a
    # single `loginctl enable-linger` time out. enable-linger is idempotent, so
    # retrying is safe.
    enable_linger() {
        _LINGER_USER="$1"
        _LINGER_ATTEMPT=1
        _LINGER_MAX_ATTEMPTS=5

        cache_sudo_credentials
        while :; do
            if run_privileged_command loginctl enable-linger -- "$_LINGER_USER"; then
                echo "Enabled systemd linger for ${_LINGER_USER}."
                return 0
            fi
            if [ "$_LINGER_ATTEMPT" -ge "$_LINGER_MAX_ATTEMPTS" ]; then
                echo "" >&2
                echo "error: could not enable systemd linger for ${_LINGER_USER} after ${_LINGER_MAX_ATTEMPTS} attempts." >&2
                echo "       Enable it manually: sudo loginctl enable-linger ${_LINGER_USER}" >&2
                exit 1
            fi
            _LINGER_ATTEMPT=$((_LINGER_ATTEMPT + 1))
            sleep 2
        done
    }

    # ---- Linux system dependency helpers ----------------------------------------

    # Returns 0 if the D-Bus user session bus is reachable.
    check_dbus_session() {
        if command -v busctl >/dev/null 2>&1; then
            busctl --user status >/dev/null 2>&1
            return $?
        elif command -v dbus-send >/dev/null 2>&1; then
            dbus-send --session --dest=org.freedesktop.DBus --print-reply \
                /org/freedesktop/DBus org.freedesktop.DBus.ListNames >/dev/null 2>&1
            return $?
        fi
        return 0 # no D-Bus tools, assume OK
    }

    # Returns 0 if loginctl linger is enabled for the current user,
    # or if loginctl is not available (cannot check).
    check_linger_enabled() {
        command -v loginctl >/dev/null 2>&1 || return 0
        [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || echo "no")" = "yes" ]
    }

    # Every apt-get this script runs goes through this rather than the bare
    # command. apt-get gives up the moment another process holds the dpkg lock
    # ("Could not get lock /var/lib/dpkg/lock-frontend. It is held by process
    # N (apt-get)"), and on a machine that has just booted that is the normal
    # state for a minute or two, because cloud-init and unattended-upgrades run
    # their own apt first. An installer that happens to land in that window
    # fails for no reason of its own, which is what CI kept hitting on freshly
    # booted VMs. Ubuntu already concedes the point for the `apt` binary, whose
    # config ships binary::apt::DPkg::Lock::Timeout "120"; the per-binary
    # scoping is exactly what leaves apt-get with no wait at all, so it is set
    # here explicitly. Bounded rather than -1 (wait forever) so a genuinely
    # stuck lock stays a failure rather than becoming a hang. An older apt that
    # does not know the option stores it and behaves as before.
    APT_GET="apt-get -o DPkg::Lock::Timeout=300"

    # ---- Linux system dependency checks (pre-download) -------------------------
    # Checks and installs pre-download dependencies (dbus, linger, curl).
    # The packages that container nodes need (uidmap, squashfs-tools,
    # fuse2fs) are not in this step: `peppy container setup` has the only
    # list of them, and installs them post-install.
    #
    # Inside containers (Docker/Podman), D-Bus and linger are irrelevant:
    # the daemon is managed by the container runtime, not systemd.
    # Only curl/wget is still checked (needed to download the archive).
    # PEPPY_NO_CONTAINER_SETUP skips D-Bus and linger as a container does.
    #
    # When PEPPY_NO_ROOT_INSTALL is set, sudo is never used. Missing
    # dependencies become hard errors with manual-install instructions.
    IN_CONTAINER=false
    if [ -n "${PEPPY_NO_CONTAINER_SETUP:-}" ] || is_running_in_container; then
        IN_CONTAINER=true
    fi

    if [ "$PLATFORM" != "apple-darwin" ]; then
        if [ -n "${PEPPY_NO_ROOT_INSTALL:-}" ]; then
            # ---------- no-root mode: verify prerequisites without sudo ----------
            if ! $IN_CONTAINER; then
                if ! check_dbus_session; then
                    echo "" >&2
                    echo "error: D-Bus user session bus is not available." >&2
                    echo "       Install D-Bus user session support manually: sudo apt-get install dbus-user-session" >&2
                    echo "" >&2
                    exit 1
                fi

                if ! check_linger_enabled; then
                    CURRENT_USER="$(id -un)"
                    echo "" >&2
                    echo "error: loginctl linger is not enabled for user ${CURRENT_USER}." >&2
                    echo "       Enable it manually: sudo loginctl enable-linger ${CURRENT_USER}" >&2
                    echo "" >&2
                    exit 1
                fi
            fi

            # Check: curl or wget (only when downloading)
            if [ -z "${ARCHIVE_PATH-}" ] && ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
                echo "" >&2
                echo "error: curl or wget is required but not found." >&2
                echo "       Install it manually: sudo apt-get install curl" >&2
                echo "" >&2
                exit 1
            fi
        else
            # ---------- normal mode: prompt for pre-download sudo changes -----
            # The apt packages to install, each with a leading space, so one
            # `apt-get install` takes them all.
            APT_PACKAGES=""
            ENABLE_LINGER_USER=""
            ALL_LABELS=""

            if ! $IN_CONTAINER; then
                if ! check_dbus_session; then
                    APT_PACKAGES="${APT_PACKAGES} dbus-user-session"
                    ALL_LABELS="${ALL_LABELS}  - Install D-Bus user session support (required for peppy background service)\n"
                fi

                # Tracked separately from APT_PACKAGES so it can be applied on
                # its own, before the package installs (see the apply block).
                if ! check_linger_enabled; then
                    ENABLE_LINGER_USER="$(id -un)"
                    ALL_LABELS="${ALL_LABELS}  - Enable systemd linger for user ${ENABLE_LINGER_USER} (allows peppy daemon to run after SSH disconnect)\n"
                fi
            fi

            # Check: curl or wget (required to download the release archive)
            if [ -z "${ARCHIVE_PATH-}" ] && ! command -v curl >/dev/null 2>&1 && ! command -v wget >/dev/null 2>&1; then
                APT_PACKAGES="${APT_PACKAGES} curl"
                ALL_LABELS="${ALL_LABELS}  - Install curl (required to download peppy)\n"
            fi

            # Prompt once for all changes, then apply. Enable linger first, while
            # logind is still healthy: installing dbus-user-session can restart
            # the system bus and leave logind briefly unreachable, which would
            # otherwise stall an immediately-following `loginctl enable-linger`.
            if [ -n "$ALL_LABELS" ]; then
                prompt_sudo_consent "$ALL_LABELS"
            fi
            if [ -n "$ENABLE_LINGER_USER" ]; then
                enable_linger "$ENABLE_LINGER_USER"
            fi
            if [ -n "$APT_PACKAGES" ]; then
                apply_sudo_fixes "${APT_GET} update -qq && ${APT_GET} install -y -qq${APT_PACKAGES}" "Pre-download dependencies configured."
            fi
        fi
    fi

    if ! command -v tar >/dev/null 2>&1; then
        echo "error: 'tar' is required to install peppy" >&2
        exit 1
    fi

    # curl_download: download $1 to $2 with curl and print the HTTP status.
    # An https URL is read over TLS 1.2 or newer, and a redirect to another
    # protocol (plain HTTP) is refused, so the archive that runs
    # `peppy container setup` under sudo cannot come from a network in the
    # middle. The credentials come from $NETRC, else from ~/.netrc.
    curl_download() {
        _URL="$1"
        _OUTPUT="$2"
        set -- -sS -L
        case "$_URL" in
        https://*) set -- "$@" --proto "=https" --tlsv1.2 ;;
        esac
        if [ -n "${NETRC:-}" ]; then
            set -- "$@" --netrc-file "$NETRC"
        elif [ -f "$HOME/.netrc" ]; then
            set -- "$@" --netrc
        fi
        curl "$@" --output "$_OUTPUT" --write-out "%{http_code}" -- "$_URL"
    }

    # wget_download: download $1 to $2 with wget. An https URL is read over
    # TLS 1.2 or newer. wget follows a redirect to plain HTTP, so the
    # download fails when the server sent one, and the archive is not
    # installed.
    wget_download() {
        _URL="$1"
        _OUTPUT="$2"
        _WGET_LOG="$(mktemp "${TMPDIR:-/tmp}/.peppy_install_wget.XXXXXXXX")"
        set -- --no-verbose --server-response
        case "$_URL" in
        https://*) set -- "$@" --secure-protocol=TLSv1_2 ;;
        esac
        if [ -n "${NETRC:-}" ]; then
            set -- "$@" "--netrc-file=$NETRC"
        elif [ -f "$HOME/.netrc" ]; then
            set -- "$@" --netrc
        fi
        _WGET_STATUS=0
        wget "$@" --output-document="$_OUTPUT" -- "$_URL" 2>"$_WGET_LOG" || _WGET_STATUS=$?
        _DOWNGRADED=false
        case "$_URL" in
        https://*) grep -qi '^ *Location: *http://' "$_WGET_LOG" && _DOWNGRADED=true ;;
        esac
        # The headers of --server-response are not for the user: show the
        # rest, such as an error of wget.
        grep -v -e '^ *[A-Za-z-]*: ' -e '^ *HTTP/' "$_WGET_LOG" >&2 || true
        rm -f "$_WGET_LOG"
        if $_DOWNGRADED; then
            echo "error: '$(mask_credentials "$_URL")' redirects to plain HTTP; the archive is not installed" >&2
            return 1
        fi
        return "$_WGET_STATUS"
    }

    BINARY="peppy-${ARCH}-${PLATFORM}"
    EXTENSION=".tgz"

    if [ "$VERSION" = "latest" ]; then
        DOWNLOAD_URL="${PEPPY_DOWNLOAD_URL:-${REPOURL%/}/latest/${BINARY}${EXTENSION-}}"
    else
        DOWNLOAD_URL="${PEPPY_DOWNLOAD_URL:-${REPOURL%/}/v${VERSION#v}/${BINARY}${EXTENSION-}}"
    fi

    echo ""
    printf "%sInstalling peppy version:%s %s\n" "$BOLD" "$RESET" "$VERSION"
    if [ -n "${ARCHIVE_PATH-}" ]; then
        printf "%sSource:%s %s\n" "$DIM" "$RESET" "$ARCHIVE_PATH"
    else
        printf "%sSource:%s %s\n" "$DIM" "$RESET" "$(mask_credentials "$DOWNLOAD_URL")"
    fi
    render_progress 5 "Preparing installer"

    TEMP_FILE="$(mktemp "${TMPDIR:-/tmp}/.peppy_install.XXXXXXXX")"
    TEMP_DIR=""

    cleanup() {
        rm -f "$TEMP_FILE"
        if [ -n "${TEMP_DIR-}" ]; then
            rm -rf "$TEMP_DIR"
        fi
    }

    trap cleanup EXIT

    if [ -n "${ARCHIVE_PATH-}" ]; then
        render_progress 25 "Reading local archive"
        cp "$ARCHIVE_PATH" "$TEMP_FILE"
        render_progress 45 "Archive ready"
    else
        render_progress 20 "Downloading release archive"
        HAVE_CURL=false
        HAVE_CURL_8_8_0=false
        if command -v curl >/dev/null 2>&1; then
            if [ "$(curl --version | (
                IFS=' ' read -r _ v _
                printf %s "${v-}"
            ))" = "8.8.0" ]; then
                HAVE_CURL_8_8_0=true
            else
                HAVE_CURL=true
            fi
        fi

        HAVE_WGET=true
        command -v wget >/dev/null 2>&1 || HAVE_WGET=false

        if ! $HAVE_CURL && ! $HAVE_WGET; then
            echo "error: you need either 'curl' or 'wget' installed for this script." >&2
            if $HAVE_CURL_8_8_0; then
                echo "error: curl 8.8.0 is known to be broken, please use a different version" >&2
            fi
            exit 1
        fi

        if $HAVE_CURL; then
            CURL_ERR=0
            HTTP_CODE="$(curl_download "$DOWNLOAD_URL" "$TEMP_FILE")" || CURL_ERR=$?
            case "$CURL_ERR" in
            35 | 53 | 54 | 59 | 66 | 77)
                if ! $HAVE_WGET; then
                    echo "error: when downloading '$(mask_credentials "$DOWNLOAD_URL")', curl has some local ssl problems with error $CURL_ERR" >&2
                    exit 1
                fi
                ;;
            0)
                if [ "${HTTP_CODE}" -eq 401 ]; then
                    echo "error: authentication failed when downloading '$(mask_credentials "$DOWNLOAD_URL")'" >&2
                    echo "       Check your .netrc file, NETRC environment variable, or hardcoded credentials in PEPPY_DOWNLOAD_URL." >&2
                    exit 1
                elif [ "${HTTP_CODE}" -lt 200 ] || [ "${HTTP_CODE}" -gt 299 ]; then
                    echo "error: '$(mask_credentials "$DOWNLOAD_URL")' is not available (HTTP ${HTTP_CODE})" >&2
                    exit 1
                fi
                HAVE_WGET=false
                ;;
            *)
                echo "error: when downloading '$(mask_credentials "$DOWNLOAD_URL")', curl fails with error $CURL_ERR" >&2
                exit 1
                ;;
            esac
        fi

        if $HAVE_WGET && ! wget_download "$DOWNLOAD_URL" "$TEMP_FILE"; then
            echo "error: '$(mask_credentials "$DOWNLOAD_URL")' is not available" >&2
            exit 1
        fi
        render_progress 45 "Download complete"
    fi

    if [ ! -s "$TEMP_FILE" ]; then
        echo "error: temporary file ${TEMP_FILE} not correctly created." >&2
        echo "       As a workaround, you can try setting TMPDIR env variable to a directory with write permissions." >&2
        exit 1
    fi

    render_progress 60 "Extracting archive"
    mkdir -p "$PEPPY_HOME"
    mkdir -p "$PEPPY_BIN_DIR"
    TEMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/.peppy_install_dir.XXXXXXXX")"
    tar -xzf "$TEMP_FILE" -C "$TEMP_DIR"

    if [ ! -f "$TEMP_DIR/bin/peppy" ]; then
        echo "error: could not find 'bin/peppy' in the downloaded archive." >&2
        exit 1
    fi

    # Install the apptainer and lima directory trees into PEPPY_BIN_DIR
    # (siblings of the peppy binary): the apptainer of this machine, the one of
    # the other Linux architecture, which builds for that platform run in an
    # emulated VM, and Lima, which runs those VMs.
    for DIR_NAME in apptainer apptainer-x86_64 apptainer-aarch64 lima; do
        if [ -d "$TEMP_DIR/bin/$DIR_NAME" ]; then
            if [ -d "$PEPPY_BIN_DIR/$DIR_NAME" ]; then
                mv "$PEPPY_BIN_DIR/$DIR_NAME" "$TEMP_DIR/old_$DIR_NAME"
            fi
            mv "$TEMP_DIR/bin/$DIR_NAME" "$PEPPY_BIN_DIR/$DIR_NAME"
        fi
    done

    # Create lima-data directory for VM instance state (preserved across upgrades)
    if [ -d "$PEPPY_BIN_DIR/lima" ] && [ ! -d "$PEPPY_HOME/lima-data" ]; then
        mkdir -p "$PEPPY_HOME/lima-data"
    fi

    render_progress 75 "Installing binaries"
    # Install binaries
    mv "$TEMP_DIR/bin/peppy" "$PEPPY_BIN_DIR/peppy"
    chmod +x "$PEPPY_BIN_DIR/peppy"

    if [ -f "$TEMP_DIR/bin/honezd" ]; then
        mv "$TEMP_DIR/bin/honezd" "$PEPPY_BIN_DIR/honezd"
        chmod +x "$PEPPY_BIN_DIR/honezd"
    fi

    if [ "$PEPPY_BIN_DIR" = "$PEPPY_HOME/bin" ]; then
        flush_progress_line
        echo "peppy installed to '${PEPPY_HOME}'"
    else
        flush_progress_line
        echo "peppy installed to '${PEPPY_BIN_DIR}' (PEPPY_HOME=${PEPPY_HOME})"
    fi
    if [ ! -f "$PEPPY_BIN_DIR/honezd" ]; then
        flush_progress_line
        echo "warning: 'honezd' was not found in the archive. 'peppy service serve' requires honezd on PATH or next to the peppy binary." >&2
    fi

    # ---- Apptainer container setup (post-install) ----------------------------
    # `peppy container setup` is the single source of truth for the system
    # prerequisites of Apptainer: it installs the packages that container
    # nodes need (uidmap, squashfs-tools, fuse2fs) and the AppArmor profile.
    # Inside containers (Docker/Podman) it runs as on a host: AppArmor
    # profiles cannot be loaded there (requires CAP_MAC_ADMIN), so it installs
    # the packages only.
    #
    # The setup ends with an error when it cannot make the fix of a failure,
    # and when the user refuses that fix: the installer then stops. A package
    # whose absence is a warning (fuse2fs) does not stop it: the setup writes
    # the warning and ends with success.
    #
    # When PEPPY_NO_ROOT_INSTALL is set, nothing is installed:
    # `peppy container status --packages` examines the packages, and fails
    # with their names and the command that installs them when a container
    # build stops without one of them. The AppArmor profile, which names
    # the path of this install, stays a step for `peppy container setup`.
    if [ "$PLATFORM" != "apple-darwin" ]; then
        if [ -n "${PEPPY_NO_CONTAINER_SETUP:-}" ]; then
            echo "Skipped Apptainer setup (PEPPY_NO_CONTAINER_SETUP is set)."
        elif [ -n "${PEPPY_NO_ROOT_INSTALL:-}" ]; then
            if ! "$PEPPY_BIN_DIR/peppy" container status --packages; then
                echo "error: peppy is installed, but no container node builds without these packages." >&2
                echo "       Install them, then run the installer again." >&2
                exit 1
            fi
            echo "Skipped Apptainer setup (PEPPY_NO_ROOT_INSTALL is set)."
            echo "Run 'peppy container setup' later if AppArmor blocks container support."
        elif ! "$PEPPY_BIN_DIR/peppy" container setup; then
            echo "error: Apptainer container setup failed." >&2
            echo "       You can retry manually: $PEPPY_BIN_DIR/peppy container setup" >&2
            exit 1
        fi
    fi

    render_progress 80 "Configuring service"
    if [ -z "${PEPPY_NO_SERVICE_INSTALL:-}" ]; then
        # Stop and remove existing service before installing the new one
        "$PEPPY_BIN_DIR/peppy" service stop >/dev/null 2>&1 || true
        "$PEPPY_BIN_DIR/peppy" service uninstall >/dev/null 2>&1 || true

        SERVICE_INSTALL_OUTPUT=""
        if ! SERVICE_INSTALL_OUTPUT=$("$PEPPY_BIN_DIR/peppy" service install 2>&1); then
            flush_progress_line
            # The output names the cause: a refused permission, or a file
            # that the daemon cannot start with (its settings, the platform
            # enrollment or the certificate of this machine).
            if [ -n "${SERVICE_INSTALL_OUTPUT-}" ]; then
                printf '%s\n' "$SERVICE_INSTALL_OUTPUT" >&2
            fi
            case "$SERVICE_INSTALL_OUTPUT" in
            *"Permission denied"* | *"permission denied"* | *"os error 13"*)
                echo "error: failed to install the peppy background service (permission denied; try: 'sudo $PEPPY_BIN_DIR/peppy service install')" >&2
                ;;
            *)
                echo "error: failed to install the peppy background service (try: '$PEPPY_BIN_DIR/peppy service install')" >&2
                ;;
            esac
            exit 1
        fi

        # Sync `repositories.json5` with the bundled defaults so any new
        # default entries shipped with this release land in pre-existing
        # configs. Operates on the local file and does not need the daemon,
        # so we can run it before the bounded `repo update` wait below.
        if ! REPO_INIT_CAPTURED=$("$PEPPY_BIN_DIR/peppy" repo init 2>&1); then
            flush_progress_line
            if [ -n "${REPO_INIT_CAPTURED-}" ]; then
                printf '%s\n' "$REPO_INIT_CAPTURED" >&2
            fi
            echo "error: repository init failed." >&2
            echo "       You can retry manually: $PEPPY_BIN_DIR/peppy repo init" >&2
            exit 1
        fi

        # Refresh repository indexes so nodes are discoverable immediately.
        # The service manager returns as soon as the daemon process is
        # launched, so wait a bounded amount for it to bind its messaging
        # listener and write its state file before giving up. We probe
        # readiness with `repo list` (a cheap daemon call that fails fast
        # when the listener isn't up) so the actual `repo update` can run
        # exactly once with its output streamed live to the terminal.
        # Capturing it via $(...) buffers everything until the command
        # exits, which makes the long refresh look like a hang.
        REPO_READY_DEADLINE_SECS=120
        REPO_READY_ELAPSED_SECS=0
        REPO_READY_CAPTURED=""
        render_progress 85 "Starting daemon"
        while : ; do
            if REPO_READY_CAPTURED=$("$PEPPY_BIN_DIR/peppy" repo list 2>&1 >/dev/null); then
                break
            fi
            if [ "$REPO_READY_ELAPSED_SECS" -ge "$REPO_READY_DEADLINE_SECS" ]; then
                flush_progress_line
                if [ -n "$REPO_READY_CAPTURED" ]; then
                    printf '%s\n' "$REPO_READY_CAPTURED" >&2
                fi
                echo "error: peppy daemon did not become ready in time." >&2
                echo "       You can retry manually: $PEPPY_BIN_DIR/peppy repo update" >&2
                exit 1
            fi
            REPO_READY_ELAPSED_SECS=$((REPO_READY_ELAPSED_SECS + 2))
            # Update the bar label with the timeout deadline so the user
            # sees the wait isn't a hang and knows when we'll give up.
            # Gated on TTY because non-TTY `render_progress` prints a full
            # new line per call, which would spam logs every 2s.
            if $IS_TTY; then
                render_progress 85 "Starting daemon (timeout in $((REPO_READY_DEADLINE_SECS - REPO_READY_ELAPSED_SECS))s)"
            fi
            sleep 2
        done

        # Daemon is ready: hand the terminal off to `peppy repo update` so
        # it can draw its own dim, in-place scrolling window (the same
        # `ScrollingOutput` widget used by `peppy node add`). `flush_progress_line`
        # terminates the `Refreshing repositories` bar with a newline so the
        # cursor is on a fresh row before peppy's first write. Without it,
        # peppy's `[INFO]` line writes on top of the progress bar and its
        # subsequent `MoveUp`/`Clear` cursor moves operate on rows we've
        # already drawn into.
        render_progress 90 "Refreshing repositories"
        flush_progress_line
        if ! "$PEPPY_BIN_DIR/peppy" repo update; then
            echo "error: repository update failed." >&2
            echo "       You can retry manually: $PEPPY_BIN_DIR/peppy repo update" >&2
            exit 1
        fi
    else
        flush_progress_line
        echo "No service install because PEPPY_NO_SERVICE_INSTALL is set"
    fi

    PATH_UPDATED=false
    PATH_ALREADY_PRESENT=false
    PATH_UPDATE_FILE=""

    render_progress 95 "Configuring shell PATH"
    if [ -n "${PEPPY_NO_PATH_UPDATE:-}" ]; then
        flush_progress_line
        echo "No path update because PEPPY_NO_PATH_UPDATE is set"
    else
        update_shell() {
            FILE="$1"
            LINE="$2"

            if [ ! -f "$FILE" ]; then
                touch "$FILE"
            fi

            if ! grep -Fxq "$LINE" "$FILE"; then
                echo >>"$FILE"
                echo "$LINE" >>"$FILE"
                PATH_UPDATED=true
                PATH_UPDATE_FILE="$FILE"
            else
                PATH_ALREADY_PRESENT=true
                PATH_UPDATE_FILE="$FILE"
            fi
        }

        case "$(basename "${SHELL-}")" in
        bash)
            LINE="export PATH=\"${PEPPY_BIN_DIR}:\$PATH\""
            update_shell ~/.bashrc "$LINE"
            ;;

        fish)
            LINE="fish_add_path ${PEPPY_BIN_DIR}"
            update_shell ~/.config/fish/config.fish "$LINE"
            ;;

        zsh)
            LINE="export PATH=\"${PEPPY_BIN_DIR}:\$PATH\""
            update_shell ~/.zshrc "$LINE"
            ;;

        tcsh)
            LINE="set path = ( ${PEPPY_BIN_DIR} \$path )"
            update_shell ~/.tcshrc "$LINE"
            ;;

        '')
            flush_progress_line
            echo "warn: Could not detect shell type." >&2
            echo "      Please permanently add '${PEPPY_BIN_DIR}' to your \$PATH to enable the 'peppy' command." >&2
            ;;

        *)
            flush_progress_line
            echo "warn: Could not update shell $(basename "$SHELL")" >&2
            echo "      Please permanently add '${PEPPY_BIN_DIR}' to your \$PATH to enable the 'peppy' command." >&2
            ;;
        esac
    fi

    # Make peppy available for the remainder of this script (and any
    # interactive shell that sources the output, e.g. eval "$(./install.sh)").
    case ":${PATH}:" in
    *":${PEPPY_BIN_DIR}:"*) ;;
    *) export PATH="${PEPPY_BIN_DIR}:${PATH}" ;;
    esac

    render_progress 100 "Installation complete"

    if $PATH_UPDATED; then
        printf "%sSuccessfully added peppy to \$PATH in %s%s\n" "$GREEN" "$PATH_UPDATE_FILE" "$RESET"
    elif $PATH_ALREADY_PRESENT; then
        printf "%speppy is already available in \$PATH via %s%s\n" "$DIM" "$PATH_UPDATE_FILE" "$RESET"
    fi

    print_banner
    echo ""
    printf "%s%s peppy is ready.%s\n\n" "$GREEN" "$OK_MARK" "$RESET"
    if $PATH_UPDATED; then
        echo "To get started, apply the PATH update and run peppy:"
        echo "  source ${PATH_UPDATE_FILE} && peppy"
    else
        echo "To get started:"
        echo "  peppy"
    fi
    echo ""
    echo "For more information visit https://docs.peppy.bot"
} && __wrap__ "$@"
