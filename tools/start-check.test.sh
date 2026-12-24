#!/bin/bash
# Tests of tools/start-check.sh. Without arguments: the script alone, in a temporary directory.
# With --systemd: also its installer, under the mail edge's real unit settings. That installs units
# and a user, so for a throwaway machine (CI) only:
#   sudo tools/start-check.test.sh --systemd
set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
T="$(mktemp -d)"
trap 'rm -rf "$T"' EXIT
fails=0

ok() { echo "ok: $1"; }
bad() {
    echo "FAIL: $1" >&2
    fails=$((fails + 1))
}
# A build that can do the names given.
build() {
    local f="$1"
    shift
    {
        echo '#!/bin/bash'
        echo '[ "${1:-}" = --capabilities ] || exec sleep 300'
        echo "printf '%s\n' 'jkbase-capabilities v1' $* 'end $#'"
    } > "$f"
    chmod 0755 "$f"
}
# The list of needs: one argument per line, header and count added.
needs() {
    { echo "jkbase-needs v1"; [ $# = 0 ] || printf '%s\n' "$@"; echo "end $#"; } > "$T/data/needs"
}
run() { "$HERE/start-check.sh" "$@" --bin "$T/bin" --needs "$T/data/needs" --keep "$T/keep" 2> "$T/said"; }
passes() { if run check "$2"; then ok "$1"; else bad "$1: $(cat "$T/said")"; fi; }
refuses() {
    if run check "$2"; then bad "$1: passed"
    elif grep -q "$3" "$T/said"; then ok "$1"
    else bad "$1: said $(cat "$T/said")"; fi
}

mkdir "$T/data"
old() { printf '#!/bin/bash\necho "error: unexpected argument" >&2\nexit 2\n' > "$T/bin"; chmod 0755 "$T/bin"; }

old
passes "no list" server
needs
passes "an empty list" server
needs "mailboxes server,edge" "platform-mail-domain server"
refuses "a build from before the flag" server "can't do: mailboxes platform-mail-domain"
build "$T/bin" mailboxes
refuses "one name missing" server "can't do: platform-mail-domain"
passes "the other service's need" edge
build "$T/bin" platform-mail-domain something-new mailboxes
passes "every name" server
build "$T/bin" mailboxes-2 platform-mail-domain
refuses "a longer name is another name" server "can't do: mailboxes"
rm "$T/bin"
refuses "no build" server "is not there"

# Output that is cut off, or right but with a failure, is no answer.
needs "mailboxes edge"
printf '#!/bin/bash\nprintf "jkbase-capabilities v1\\nmailboxes\\n"\n' > "$T/bin"; chmod 0755 "$T/bin"
refuses "an answer cut off" edge "can't do"
printf '#!/bin/bash\nprintf "jkbase-capabilities v1\\nmailboxes\\nend 1\\n"; exit 1\n' > "$T/bin"
refuses "an answer that failed" edge "can't do"

# A list that isn't whole refuses even a build that can do everything.
build "$T/bin" mailboxes
unreadable() { refuses "list: $1" server "write-needs"; }
: > "$T/data/needs"; unreadable "empty file"
printf 'jkbase-needs v1\n' > "$T/data/needs"; unreadable "header only"
printf 'jkbase-needs v1\nmailboxes server\n' > "$T/data/needs"; unreadable "no count"
printf 'jkbase-needs v1\nmailboxes server\nend 2\n' > "$T/data/needs"; unreadable "wrong count"
printf 'jkbase-needs v1\nmailboxes server\nend 1\nx\n' > "$T/data/needs"; unreadable "more after the end"
printf 'jkbase-needs v2\nend 0\n' > "$T/data/needs"; unreadable "another format"
printf 'jkbase-needs v1\nmailboxes serv\0er\nend 1\n' > "$T/data/needs"; unreadable "a NUL"
printf 'jkbase-needs v1\nend 0' > "$T/data/needs"; unreadable "no last newline"
needs "$(printf 'x%.0s' {1..65}) server"; unreadable "a name too long"
needs "mailboxes"; unreadable "no services"
needs "mailboxes server;edge"; unreadable "strange services"
head -c 300 /dev/urandom > "$T/data/needs"; unreadable "noise"
rm "$T/data/needs"; mkdir "$T/data/needs"; unreadable "a directory"
rmdir "$T/data/needs"; ln -s nowhere "$T/data/needs"; unreadable "a dangling link"
rm "$T/data/needs"
if [ "$(id -u)" != 0 ]; then
    needs "mailboxes server"; chmod 0 "$T/data/needs"; unreadable "no permission"
    rm -f "$T/data/needs"; chmod 0 "$T/data"
    refuses "a hidden directory is not an absent list" server "can't be read from here"
    chmod 0755 "$T/data"
fi

# Putting back the last build that passed.
rm -rf "$T/keep"
needs "mailboxes server"
if run restore server; then bad "restore without a kept build"; else ok "nothing kept, nothing restored"; fi
build "$T/bin" mailboxes
passes "the good build" server
cp "$T/bin" "$T/good"
old
refuses "the old build" server "can't do"
cmp -s "$T/keep/server" "$T/good" && ok "a refused build is not kept" || bad "the refused build was kept"
ln "$T/bin" "$T/hardlink"
run restore server || bad "restore: $(cat "$T/said")"
cmp -s "$T/bin" "$T/good" && [ -x "$T/bin" ] && ok "restored" || bad "not restored"
cmp -s "$T/hardlink" "$T/good" && bad "written in place" || ok "replaced by rename"
passes "the restored build" server
needs "mailboxes server" "later server"
if run restore server; then bad "restored a build that can't start"; else ok "a kept build is judged too"; fi

# What is kept is the last build that started: not the first ever, nor one only judged.
needs "mailboxes server"
build "$T/bin" mailboxes second
run judge server || bad "judge: $(cat "$T/said")"
cmp -s "$T/keep/server" "$T/good" && ok "judging keeps nothing" || bad "a judged build was kept"
passes "a newer good build" server
cp "$T/bin" "$T/good"
old
if run judge server; then bad "judge passed the old build"; else ok "judge refuses"; fi
mv "$T/bin" "$T/real"
ln -s "$T/real" "$T/bin"
run restore server || bad "restore through a link: $(cat "$T/said")"
[ -L "$T/bin" ] && cmp -s "$T/real" "$T/good" && ok "restored the newer one, through a link" ||
    bad "restore: the link or the newer build is gone"
[ -z "$(find "$T" -name '*.??????')" ] && ok "no temporary files" || bad "temporary files left"
rm "$T/bin"
printf '#!/bin/bash\nexec sleep 30\n' > "$T/bin"; chmod 0755 "$T/bin"
SECONDS=0
run check server --wait 1 && bad "a build that hangs passed"
[ "$SECONDS" -lt 15 ] && grep -q "can't do" "$T/said" && ok "a build that hangs is refused" || bad "waited $SECONDS s for a build that hangs"

# tools/judge-server-build.sh, as a deploy sources it: sudo and the installed check are stand-ins.
# $1: what the script does after sourcing it; $2: whether the check passes the build.
deploy() {
    sed "s#/usr/local/sbin/jkbase-start-check#$T/check#" "$HERE/judge-server-build.sh" > "$T/judge.sh"
    printf '#!/bin/bash\necho "$1" >> "%s"\n[ "$1" = restore ] || exit %s\n' "$T/did" "$2" > "$T/check"
    chmod 0755 "$T/check"
    : > "$T/did"
    timeout 20 bash -euo pipefail -c "sudo() { \"\$@\"; }; source '$T/judge.sh'; $1" > /dev/null 2>&1
    code=$?
    did="$(tr '\n' ' ' < "$T/did")"
}
deployed() {
    [ "$code" = "$2" ] && [ "$did" = "$3" ] && ok "deploy: $1" || bad "deploy: $1: exit $code, did $did"
}
deploy "judge_server_build" 0; deployed "a good build" 0 "judge "
deploy "judge_server_build; echo no >> '$T/did'" 1; deployed "a refused build stops it" 1 "judge restore judge restore "
deploy "false; judge_server_build" 1; deployed "a build that failed halfway" 1 "judge restore "
deploy "false" 0; deployed "a build that failed, the server's good" 1 "judge "
deploy "(sleep 0.5; kill -TERM \$\$) & sleep 1" 1; deployed "a signal" 143 "judge restore "

systemd_part() {
    local unit=/etc/systemd/system/jkbase-mail.service conf
    [ ! -e /var/jkbase ] && [ ! -e "$unit" ] || { bad "not a throwaway machine"; return; }
    id jkbase-mail > /dev/null 2>&1 ||
        useradd --system --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin jkbase-mail
    mkdir -p /var/jkbase
    build /usr/local/bin/jkbase-mail mailboxes
    build /usr/local/bin/fake-server mailboxes
    printf '[Service]\nExecStart=/usr/local/bin/fake-server\n' > /etc/systemd/system/jkbase.service
    # The real unit but for what this machine lacks: the sockets and the credential.
    grep -vE '^(Sockets|LoadCredential|Wants|After)=' "$HERE/units/jkbase-mail.service" > "$unit"
    systemctl daemon-reload
    "$HERE/install-start-check.sh" || { bad "installer"; return; }
    "$HERE/install-start-check.sh" > /dev/null && ok "installer, twice" || bad "installer, again"
    conf="$unit.d/05-start-check.conf"

    starts() {
        systemctl reset-failed jkbase-mail 2> /dev/null
        if systemctl restart jkbase-mail 2> /dev/null; then got=yes; else got=no; fi
        systemctl stop jkbase-mail
        if [ "$got" = "$2" ]; then ok "edge unit: $1"
        else bad "edge unit: $1"; journalctl -u jkbase-mail -n 20 --no-pager >&2; fi
    }
    starts "no list" yes
    printf 'jkbase-needs v1\nmailboxes server,edge\nend 1\n' > /var/jkbase/needs
    chmod 0600 /var/jkbase/needs
    chmod 0700 /var/jkbase
    starts "a build that can" yes
    build /usr/local/bin/jkbase-mail
    starts "a build that can't" no
    jkbase-start-check restore edge && starts "the restored build" yes || bad "restore edge"
    systemctl restart jkbase && ok "server unit: a build that can" || bad "server unit"
    systemctl stop jkbase
    build /usr/local/bin/fake-server
    systemctl restart jkbase 2> /dev/null && bad "server unit: a build that can't" || ok "server unit: refused"
    # Inside the sandbox the list can't be seen; that must refuse, not pass.
    sed -i 's/=+/=/' "$conf"
    systemctl daemon-reload
    starts "without the +, a good build is refused" no
}
[ "${1:-}" != --systemd ] || systemd_part

[ "$fails" = 0 ] || { echo "$fails failed" >&2; exit 1; }
echo "all passed"
