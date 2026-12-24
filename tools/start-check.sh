#!/bin/bash
# Refuse to start a build that would lose data this machine holds (docs/start-check.md).
#
#   jkbase-start-check check   server|edge   may the build at the service's path start?
#   jkbase-start-check judge   server|edge   the same, before a restart: keeps no copy yet
#   jkbase-start-check restore server|edge   put the last build that passed back at that path
#
#   --needs FILE   the list the server keeps          (default /var/jkbase/needs)
#   --bin FILE     the build, instead of the unit's ExecStart
#   --keep DIR     where builds that passed are kept  (default /var/lib/jkbase-start-check)
#   --wait SECS    how long the build may take to say what it can do   (default 60)
#
# Installed by tools/install-start-check.sh as /usr/local/sbin/jkbase-start-check and run by an
# `ExecStartPre=+` in a drop-in of its own. It belongs to the machine, not to a release: so it also
# judges a rollback done by hand, or by a deploy script that has never heard of it.
#
# The rule: when in doubt, refuse. A refused start is loud and undone by starting a newer build;
# lost mail is neither. Only one thing passes unseen: no list at all, as on a first install.
set -uo pipefail
export LC_ALL=C PATH=/usr/sbin:/usr/bin:/sbin:/bin

say() { echo "start check: $*" >&2; }
refuse() {
    say "REFUSED ($SERVICE): $*"
    exit 1
}
usage() {
    say "usage: check|judge|restore server|edge [--needs FILE] [--bin FILE] [--keep DIR] [--wait SECS]"
    exit 2
}

MODE="${1:-}"
SERVICE="${2:-}"
[ $# -ge 2 ] || usage
shift 2
case "$MODE" in check | judge | restore) ;; *) usage ;; esac
case "$SERVICE" in
    server) UNIT=jkbase.service ;;
    edge) UNIT=jkbase-mail.service ;;
    *) usage ;;
esac
NEEDS=/var/jkbase/needs
KEEP=/var/lib/jkbase-start-check
WAIT=60
BIN=
while [ $# -gt 0 ]; do
    [ $# -ge 2 ] || usage
    case "$1" in
        --needs) NEEDS="$2" ;;
        --bin) BIN="$2" ;;
        --keep) KEEP="$2" ;;
        --wait) WAIT="$2" ;;
        *) usage ;;
    esac
    shift 2
done
KEPT="$KEEP/$SERVICE"

# Does the text in the array `lines` have this first line, and a last line counting those between?
whole() {
    local n=${#lines[@]}
    [ "$n" -ge 2 ] && [ "${lines[0]}" = "$1" ] && [ "${lines[n - 1]}" = "end $((n - 2))" ]
}

# `needed`: the names in the list that bind this service.
needed=()
read_needs() {
    local dir lines line bad
    if [ ! -e "$NEEDS" ] && [ ! -L "$NEEDS" ]; then
        dir="$(dirname "$NEEDS")"
        # "Not there" from inside a sandbox that hides the directory means nothing.
        if [ -e "$dir" ] && { [ ! -r "$dir" ] || [ ! -x "$dir" ]; }; then
            refuse "$dir can't be read from here, so neither can the list of needs"
        fi
        return
    fi
    bad="$NEEDS can't be read as a list of needs. Write it again from the control store, with the
server stopped: 'jkbase-server write-needs' of any build that has it"
    # mapfile would cut a line short at a NUL, and take a last line that isn't whole.
    [ "$(tr -d '\0' 2>/dev/null < "$NEEDS" | wc -c)" = "$(wc -c 2>/dev/null < "$NEEDS")" ] || refuse "$bad"
    [ -z "$(tail -c 1 -- "$NEEDS" 2>/dev/null)" ] || refuse "$bad"
    { mapfile -t lines < "$NEEDS"; } 2>/dev/null || refuse "$bad"
    whole "jkbase-needs v1" || refuse "$bad"
    for line in "${lines[@]:1:${#lines[@]}-2}"; do
        [[ "$line" =~ ^([a-z0-9][a-z0-9-]{0,63})\ ([a-z]+(,[a-z]+)*)$ ]] || refuse "$bad"
        # A service this script has never heard of is a later release's, and not the one that starts.
        [[ ",${BASH_REMATCH[2]}," == *",$SERVICE,"* ]] && needed+=("${BASH_REMATCH[1]}")
    done
}

# `missing`: what is needed and the build $1 doesn't name. A build that fails, hangs or prints
# anything else can do nothing: that is how one from before the flag answers.
missing=()
judge() {
    local lines=() out name can
    missing=()
    [ ${#needed[@]} -gt 0 ] || return 0
    if out="$(cd / && env -i timeout -k 5 "$WAIT" "$1" --capabilities 2>/dev/null < /dev/null)"; then
        mapfile -t lines <<< "$out"
        whole "jkbase-capabilities v1" || lines=()
    fi
    for name in "${needed[@]}"; do
        for can in "${lines[@]:1}"; do
            [ "$can" = "$name" ] && continue 2
        done
        missing+=("$name")
    done
    [ ${#missing[@]} -eq 0 ]
}

# The build systemd would start. Asked each time, so a changed ExecStart is judged, not remembered.
find_bin() {
    [ -n "$BIN" ] && return
    local shown
    shown="$(systemctl show -p ExecStart --value "$UNIT" 2>/dev/null)"
    # Exactly one `{ path=… ; argv[]=… }`.
    if [ "$(grep -o '{ path=' <<< "$shown" | wc -l)" = 1 ]; then
        BIN="$(sed -n 's/^{ path=\(\/[^;]*\) ; argv\[\]=.*/\1/p' <<< "$shown")"
    fi
    [ -n "$BIN" ]
}

# Copy $1 over $2 by rename. Never in place: $2 may be running, or be cargo's hard link.
put() {
    local tmp
    # A name of its own: a deploy and a crash's restart may both be here.
    tmp="$(mktemp -- "$2.XXXXXX")" || return 1
    # shellcheck disable=SC2064 # this name, now
    trap "rm -f -- $(printf %q "$tmp")" EXIT
    if cp -p -- "$1" "$tmp" && sync -- "$tmp" && mv -fT -- "$tmp" "$2"; then
        return 0
    fi
    rm -f -- "$tmp"
    return 1
}

stamp() { stat -L -c '%s %Y' -- "$1" 2>/dev/null; }

keep() {
    [ "$(stamp "$BIN")" = "$(stamp "$KEPT")" ] && return
    if ! { mkdir -p "$KEEP" && put "$BIN" "$KEPT"; }; then
        say "warning: no copy of $BIN was kept; a refused deploy could not be undone"
    fi
}

read_needs
if ! find_bin; then
    [ "$MODE" != restore ] && [ ${#needed[@]} -eq 0 ] && exit 0
    refuse "can't tell which build $UNIT starts"
fi

case "$MODE" in
    check | judge)
        [ -f "$BIN" ] || refuse "$BIN is not there"
        judge "$BIN" || refuse "$BIN can't do: ${missing[*]}. This machine's data needs it, and
would be lost under this build. Start a newer build"
        [ "$MODE" = judge ] || keep
        ;;
    restore)
        [ -f "$KEPT" ] || refuse "no build that passed was kept in $KEEP"
        judge "$KEPT" || refuse "the kept build can't do: ${missing[*]}. Install a newer build"
        # Through a link, so that the link stays.
        put "$KEPT" "$(readlink -f -- "$BIN")" || refuse "couldn't write $BIN"
        say "$BIN is the last build that passed again"
        ;;
esac
