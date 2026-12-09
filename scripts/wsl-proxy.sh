#!/bin/sh
# ProxyCommand for an ssh worker inside WSL2 on a Windows machine (docs/hosts.md, `windows`):
#
#   ProxyCommand /path/to/wsl-proxy.sh <windows login> <distro> <sshd port>
#
# 1. Logs in to the Windows OpenSSH server and runs the distro's keeper through wsl.exe
#    (`xdis-wsl-keeper`, installed by scripts/setup-wsl-arch.sh). WSL starts on demand, with or without
#    a desktop login. The keeper starts sshd and prints the distro's address on WSL's NAT switch, which
#    changes whenever WSL restarts. Then it stays while connections to sshd last: WSL stops a distro
#    about 15 s after its last wsl.exe process ends, and open ssh connections don't count.
# 2. Forwards to that address with `ssh -W`, through the same Windows server.
#
# Not 127.0.0.1 (WSL's localhost forwarding), and not `wsl.exe … sshd -i` over a pipe: both go through
# WSL's Windows-to-Linux relay, which stalls for good when data flows both ways at once (60 MB each
# way: stuck after 49 MB), and a pipe never passes a closed connection on to the distro.
set -u
login=$1 distro=$2 port=$3
out=$(mktemp)
ssh -o BatchMode=yes "$login" "wsl.exe -d $distro -u root -- /usr/local/bin/xdis-wsl-keeper $port" \
    </dev/null >"$out" 2>/dev/null &
keeper=$!
addr=
tries=0
while [ -z "$addr" ]; do
    addr=$(tr -d '\r\000' <"$out" | awk '/inet /{ split($4, a, "/"); print a[1]; exit }')
    if [ -z "$addr" ]; then
        tries=$((tries + 1))
        if [ "$tries" -gt 300 ] || ! kill -0 "$keeper" 2>/dev/null; then
            echo "wsl-proxy: no address for $distro on $login" >&2
            kill "$keeper" 2>/dev/null
            rm -f "$out"
            exit 1
        fi
        sleep 0.1
    fi
done
rm -f "$out"
ssh -o BatchMode=yes -W "$addr:$port" "$login"
status=$?
kill "$keeper" 2>/dev/null
exit "$status"
